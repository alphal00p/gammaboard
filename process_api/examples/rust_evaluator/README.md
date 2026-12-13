# Rust Ragged-Domain Evaluator

Standalone process evaluator built on the [Rust SDK](../../rust/README.md) and
packaged with Apptainer.

For a local worker, build directly from the repository root:

```bash
cargo build --release --locked --manifest-path process_api/examples/rust_evaluator/Cargo.toml
```

Set the run card's `command` to the absolute path of the resulting
`rust-evaluator-worker` binary. It depends only on the SDK crate, not on GammaBoard's
native backends.
The bundled [run card](run.toml) uses uniform sampling; its default command uses
the container option below.

- `src/main.rs` declares the domain and implements the SDK's `Evaluator` trait.
- `src/evaluator.rs` is the integrand: one form per discrete path.

The project is its own Cargo workspace and uses the SDK by relative path. Outside
this repository, depend on it by Git revision as the [SDK guide](../../rust/README.md)
shows.

Build the worker image from the repo root:

```bash
just process-rust-evaluator-sif
```

Or build it directly from this directory:

```bash
apptainer build runtime.sif apptainer.def
```

Run config can then start it with:

```toml
command = ["apptainer", "exec", "$resources/../process_api/examples/rust_evaluator/runtime.sif", "rust-evaluator-worker"]
cwd = "$resources"
```

The evaluator consumes ragged row-major batches. The demo domain is:

```text
d0 = 0 -> 3 continuous dimensions
d0 = 1, d1 = 0 -> 1 continuous dimension
d0 = 1, d1 = 1, d2 in 0..=4 -> 5 continuous dimensions
```

The worker declares this domain. `evaluator.domain` in the run card asserts it, and
`args.scale` is optional:

```toml
args = { scale = 1.0 }
domain = { discrete = { axis_label = "d0", branches = [
  { index = 0, domain = { rectangular = { discrete_cardinalities = [], continuous_dims = 3 } } },
  { index = 1, domain = { discrete = { axis_label = "d1", branches = [
    { index = 0, domain = { rectangular = { discrete_cardinalities = [], continuous_dims = 1 } } },
    { index = 1, domain = { rectangular = { discrete_cardinalities = [5], continuous_dims = 5 } } },
  ] } } },
] } }
```
