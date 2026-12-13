//! Worker SDK and wire protocol for GammaBoard process workers.
//!
//! GammaBoard starts external evaluators, samplers, materializers and batch
//! transforms as child processes and talks to them over stdin/stdout with
//! `gammaboard-jsonrpc-v10`. Implement one role trait and hand the type to its
//! runner; the SDK owns framing, dispatch, array encoding and validation.
//!
//! ```no_run
//! use gammaboard_process::{
//!     run_evaluator, Batch, Domain, EvaluationBatch, EvaluationRequest, Evaluator,
//!     EvaluatorDescriptor, Result,
//! };
//!
//! struct Square;
//!
//! impl Evaluator for Square {
//!     fn new(_domain: Option<&Domain>, _args: serde_json::Value) -> Result<Self> {
//!         Ok(Self)
//!     }
//!     fn descriptor(&self) -> EvaluatorDescriptor {
//!         EvaluatorDescriptor::values(Domain::continuous(1), ["value"])
//!     }
//!     fn evaluate(&mut self, batch: &Batch, _: &EvaluationRequest) -> Result<EvaluationBatch> {
//!         Ok(EvaluationBatch::values(
//!             batch.rows().map(|row| row.continuous[0].powi(2)).collect(),
//!         ))
//!     }
//! }
//!
//! fn main() {
//!     run_evaluator::<Square>()
//! }
//! ```
//!
//! The [wire] module is the transport itself, for hosts and for workers that
//! need a hand-written loop.

pub mod batch;
pub mod client;
mod domain;
mod error;
pub mod evaluation;
mod feedback;
mod log;
mod roles;
mod runner;
pub mod wire;

pub use batch::{Batch, BatchCodec, Row, Weights};
pub use domain::{DiscreteAxisRole, Domain, DomainBranch};
pub use error::{Error, Result};
pub use evaluation::{
    EvaluationBatch, EvaluationRequest, EvaluatorDescriptor, Observables, ResponseRow,
    ResponseRows, SampleDetails, SampleDiagnostics, ScalarProjection,
};
pub use feedback::{Feedback, StratumAssignments};
pub use log::{log, Level};
pub use roles::{
    BatchTransform, Evaluator, FixedDim, Generation, Materializer, SampleBatch, Sampler,
    SamplerInit, Subspace,
};
pub use runner::{
    progress, run_batch_transform, run_evaluator, run_materializer, run_sampler,
    serve_batch_transform, serve_evaluator, serve_materializer, serve_sampler,
};
pub use wire::PROTOCOL;
