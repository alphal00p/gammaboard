# GammaBoard process SDK for Rust

Role traits, runners and the wire protocol for external evaluators, samplers,
materializers and batch transforms using `gammaboard-jsonrpc-v10`. It is the Rust
counterpart of the [Python SDK](../python/README.md) and the transport GammaBoard
itself uses. Its only dependencies are `serde` and `serde_json`.

## Use it

Depend on the GammaBoard revision your service runs, since the protocol version is
part of the crate:

```toml
[dependencies]
gammaboard-process = { git = "https://github.com/alphal00p/gammaboard", rev = "<revision>" }
serde_json = "1"
```

Implement one role trait and pass the type to its runner:

```rust
use gammaboard_process::{
    run_evaluator, Batch, Domain, EvaluationBatch, EvaluationRequest, Evaluator,
    EvaluatorDescriptor, Result,
};

struct Square;

impl Evaluator for Square {
    fn new(_domain: Option<&Domain>, _args: serde_json::Value) -> Result<Self> {
        Ok(Self)
    }
    fn descriptor(&self) -> EvaluatorDescriptor {
        EvaluatorDescriptor::values(Domain::continuous(1), ["value"])
    }
    fn evaluate(&mut self, batch: &Batch, _: &EvaluationRequest) -> Result<EvaluationBatch> {
        Ok(EvaluationBatch::values(
            batch.rows().map(|row| row.continuous[0].powi(2)).collect(),
        ))
    }
}

fn main() {
    run_evaluator::<Square>()
}
```

```toml
[evaluator]
kind = "process_evaluator"
command = ["/path/to/worker"]
```

| Role | Trait | Runner | Required methods |
| --- | --- | --- | --- |
| Evaluator | `Evaluator` | `run_evaluator` | `new`, `descriptor`, `evaluate` |
| Sampler | `Sampler` | `run_sampler` | `new`, `from_snapshot`, `generate`, `feedback`, `snapshot` |
| Materializer | `Materializer` | `run_materializer` | `new`, `materialize_batch` |
| Batch transform | `BatchTransform` | `run_batch_transform` | `new`, `transform_batch` |

The runner owns framing, dispatch, array encoding and validation of what the
worker returns. A callback error becomes a JSON-RPC error and the worker keeps
serving. `serve_*` is the same loop over any reader and writer, for tests.

- Stdout carries the protocol. Write logs with `gammaboard_process::log`, or
  anything else to stderr.
- `gammaboard_process::progress` reports activity during a long callback.
- `Result` accepts any `std::error::Error` through `?`; `ensure!` and `Error::msg`
  cover the rest.
- `cargo doc -p gammaboard-process --open` has the reference for every type.

## Examples

- [`examples/uniform_sampler.rs`](examples/uniform_sampler.rs): a sampler with exact
  snapshot recovery.
- [Rust evaluator](../examples/rust_evaluator/README.md): a standalone project on a
  nested, ragged domain, packaged with Apptainer.

## Without the runners

`gammaboard_process::wire` is the transport alone: `read_request`, `send_result`,
`send_error`, `send_progress` and the frame limits. `BatchCodec` decodes and
encodes coordinate arrays for a domain. Programs that drive the protocol themselves, such as the
[synthetic evaluator wrapper](../../benchmarks/synthetic/main.rs), use these directly. The [wire protocol](../protocol.md) is the specification; the
[execution model](../../docs/execution-model.md) defines what each role must do.

## The host half

GammaBoard is built on this crate too, so both ends of the protocol share one
implementation. `gammaboard_process::client` builds request envelopes and the
`initialize` parameters and parses replies (`request`, `initialize`, `parse_reply`,
`expect_ack`); `wire::read_frame_with` reads a frame and hands text printed between
frames to a callback. `BatchCodec::encode_rows` writes rows straight into a binary
block, `decode_binary_parts` hands the decoded arrays over
without a copy, `validate_parts` checks arrays that live elsewhere, and
`ResponseRows` reads the rows of an evaluate response, whole or field by field. Process management,
deadlines and logging stay with the caller. The
[Python SDK](../python/README.md#backends) binds the same code.
