# GammaBoard process SDK

Python interfaces and runners for external evaluators, samplers, materializers and
transforms using `gammaboard-jsonrpc-v10`. Install from this directory into the
environment containing your worker's scientific dependencies:

```bash
python -m pip install .
```

## The compiled module

The wire codecs and their validation exist once, in the
[Rust SDK](../rust/README.md) that GammaBoard itself uses. Installing the package
compiles it into `gammaboard_process._native` with [maturin](https://www.maturin.rs),
so installing from source needs a Rust toolchain; CI also builds abi3 wheels for
Linux and macOS (the `python-wheels` job). The module covers frame parsing with the
protocol's size limits, batch validation against the domain, the evaluation row
format, and descriptor and request validation. It borrows NumPy arrays through the
buffer protocol and copies nothing on the way in. Role classes, runners and arrays
stay in Python.

There is no Python implementation of the codecs, so the package cannot be imported
from an unbuilt source tree. When working in this repository, where tests, checkers
and benchmarks use `PYTHONPATH=process_api/python/src`, run
`python -m pip install -e process_api/python` once and again after changing Rust
code: it builds the module into the source tree.

Use the SDK from the same GammaBoard revision. The [process-worker guide](../README.md)
is the reference for setup, Python callbacks, snapshots, examples and the standalone
protocol/lifecycle checker. The [execution model](../../docs/execution-model.md) defines runtime
ownership and recovery; the [wire protocol](../protocol.md) specifies encoding for
workers in any language. Rust workers use the [`gammaboard-process` crate](../rust/README.md).
