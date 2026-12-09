use serde::Deserialize;
use serde_json::Value;

#[path = "../../common/wire.rs"]
mod wire;
pub use wire::{read_request, send_error, send_result};

#[derive(Debug, Deserialize)]
pub struct InitializeParams {
    pub protocol: String,
    pub role: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub domain: Value,
}

#[derive(Debug, Deserialize)]
pub struct EvalBatchParams {
    pub nr_samples: usize,
    pub outputs: Value,
    pub encoding: String,
    pub xs_discrete_offsets: Option<Vec<usize>>,
    pub xs_continuous_offsets: Option<Vec<usize>>,
}
