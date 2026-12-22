//! GammaLoop for GammaBoard.
//!
//! Without features this crate is [`config`]: the evaluator settings GammaBoard
//! reads from run cards. The `gammaloop` feature adds the evaluator itself and
//! the `gammaloop_process` worker, which serves it over the process protocol.
//! GammaBoard's optional in-process backend uses the same [`GammaLoopEvaluator`].

pub mod config;
mod error;
#[cfg(feature = "gammaloop")]
mod evaluator;
#[cfg(feature = "gammaloop")]
mod fp;
#[cfg(feature = "gammaloop")]
pub mod metadata;
#[cfg(feature = "gammaloop")]
mod row_failure;
#[cfg(feature = "gammaloop")]
mod worker;

pub use config::GammaLoopParams;
pub use error::{Error, ErrorKind, ResultExt};
#[cfg(feature = "gammaloop")]
pub use evaluator::{GammaLoopEvaluator, PointOutput, details, diagnostics, havana_sample};
#[cfg(feature = "gammaloop")]
pub use row_failure::{WarningSink, is_nan_or_unstable};
#[cfg(feature = "gammaloop")]
pub use worker::Worker;
