# Floating-point environment: proposals for FeynKit and Symbolica

Status: sent upstream; answered in GammaLoop `323cf460c33a8e15bbb1e69fd3f3608477e43488`
(PR #412), which GammaBoard now pins. Line numbers below refer to FeynKit
(`crates/feynkit-observables` in the GammaLoop repository) at
`bedb753f596671ef2398985e8128b0eb2d0655f6`, and Symbolica at
`8eb7c3729d6abefc916decc1bdf0c06536f8af80`, as when the proposals were written.

## Outcome

Implemented in `323cf460c3`:

- **Proposal 1.** Finite moment mismatches return
  `ObservableError::InconsistentMoments(Box<MomentMismatch>)`. The error names the
  histogram, the location (bin, flow bin, total, aggregate, dyadic node or bin pair),
  the check, the sample and entry counts, the mean, the co-moment, the actual and
  expected values and the tolerance. `InvalidMoments` remains for structural failures
  only: non-finite or negative values and shape mismatches.
- **Proposal 2, option 1.** `MomentMismatch::float_environment` holds
  `FloatEnvironment::current()` of the validating thread, from the two probes above.
- `ObservableError` and the new types are `#[non_exhaustive]`, and the documentation
  states that moments must be accumulated with gradual underflow.

Declined or out of scope:

- A wider FTZ tolerance or an opt-in: FeynKit keeps rejecting, as recommended below.
- Proposal 2, option 2: detecting FTZ/DAZ where the data is accumulated.
- The Symbolica MXCSR save/restore. GammaLoop's development environment builds with
  GCC 15 or later, which no longer links `crtfastmath.o` into shared objects.
  Evaluators compiled with GCC before 13 still need GammaBoard's own guard
  (`src/utils/float_env.rs`).

GammaBoard therefore reports FeynKit's error unchanged and no longer repeats the
moment checks itself to locate a failure.

## Summary

A host program loaded GammaLoop integrand libraries through Symbolica's
`CompiledComplexEvaluator::load`. They were compiled with Symbolica's default
`CompileOptions` (`-ffast-math -funsafe-math-optimizations`) by g++ 12. GCC before
13 links `crtfastmath.o` into such shared objects, and its constructor runs on the
thread that calls `dlopen`. That constructor enabled flush-to-zero (FTZ) and
denormals-are-zero (DAZ), taking MXCSR from 0x1f80 to 0x9fe0. Observable
accumulation on that thread, and on threads it created later, then lost subnormal
products. FeynKit rejected the batches with
`non-finite or inconsistent histogram moments` (`ObservableError::InvalidMoments`),
without naming a histogram, bin or value.

Proposals:

- **FeynKit**:
  - Make the error say which histogram entry failed, which check failed and with what
    numbers. Include the floating-point environment of the thread that validates.
  - Keep rejecting data accumulated under FTZ/DAZ; do not widen the tolerance by default.
  - Optionally, detect FTZ/DAZ where the data is accumulated.
- **Symbolica**: save MXCSR before every `libloading::Library::new` call in
  `src/evaluate/backend.rs` and restore its control bits afterwards. A loaded
  evaluator then cannot change the floating-point environment of the program that
  loads it.

## Background

- **When `crtfastmath.o` is linked.**
  - GCC before 13 links it when `-ffast-math`, `-Ofast` or
    `-funsafe-math-optimizations` is given at link time, even with `-shared`.
  - Its constructor (`set_fast_math`) sets MXCSR bit 15 (FTZ) and bit 6 (DAZ) on x86.
    On AArch64 it sets FPCR.FZ.
  - GCC 13 stopped linking it for `-shared`
    ([PR55522](https://gcc.gnu.org/pipermail/gcc-bugs/2023-January/810624.html),
    [patch series](https://gcc.gnu.org/pipermail/gcc-patches/2023-January/610756.html)).
    On x86, `-mno-daz-ftz` also suppresses it.
  - Clang made the same change in 2024
    ([llvm-project #80475](https://lists.llvm.org/pipermail/cfe-commits/Week-of-Mon-20240422/571351.html)).
  - g++ 12 is still the default compiler of Debian 12, so the trigger is common.
- **Which threads are affected.** MXCSR is per thread, and constructors run on the
  thread that calls `dlopen`. On Linux, new threads start with their creator's MXCSR,
  so thread pools created after the load inherit FTZ/DAZ.
- **Verified with gcc 15.2.** A `-shared -ffast-math` library leaves the loader in
  the IEEE default. The same source linked explicitly with
  `$(gcc -print-file-name=crtfastmath.o)` switches it to FTZ/DAZ.
- **Why FTZ matters for moments.**
  - FTZ turns every result below `f64::MIN_POSITIVE` (2^-1022) into zero; DAZ reads
    every subnormal operand as zero.
  - In our NLO runs about 1% of draws carry weights between 1e-274 and 1e-140. In
    low-pT bins filled only by such draws, w² and the merge corrections are subnormal.
    FTZ drops them, and it drops different ones on the raw path and the centered path.

## FeynKit

### What fails

`CenteredMoment::validate_raw` (`src/correlations.rs:520`) checks:

- the raw sum against `mean·N`;
- the raw sum of squares against `co_moment + (mean·N)·mean`.

It uses `agrees_with_floor` (`:490`), whose tolerance is
`64·ε·N·max(|actual|, |expected|, scale)`. The squares also get an absolute floor of
`subnormal_roundoff(N) = N·2^-1074` (`:510`). That floor allows one subnormal spacing
per product, which assumes gradual underflow. Under FTZ, one product can lose up to
2^-1022, which is 2^52 times more.

Run 8 of our campaign, batch 7536951071939047947, histogram `higgs_log_pt`,
bin 14:

| Quantity | Value |
| --- | --- |
| samples N | 2162 |
| entries | 7 |
| mean | -8.994327200490603e-155 |
| co_moment | 3.7796122473248024e-302 |
| raw sum | -1.944573540746069e-151 (agrees: tolerance 2.8e-160) |
| raw sum of squares | 3.7813662553697033e-302 |
| expected square `co + N·mean²` | 3.781361260393891e-302 |
| difference | 4.994975812269025e-308 (relative 1.32e-6) |
| tolerance used | 1.161781972896e-312 (relative); floor 1.068e-320 |
| difference / tolerance | 42,994 |
| difference / mean² | 6.17 (mean² = 8.09e-309 is subnormal) |
| difference / `f64::MIN_POSITIVE` | 2.24 |

The difference amounts to a few flushed products, each just below 2^-1022. This is
not rounding error.

Validation also depends on the thread that runs it. Under DAZ, the validating
arithmetic reads the same subnormals as zero, so it can agree with flushed data.
Another batch of the same run, 7536951070391349762, failed this way: `higgs_log_pt`
bin 6, 4 entries, mean 4.9e-161. It passed validation on the FTZ/DAZ thread that
accumulated it, and failed when the receiving side validated it again on a thread
with the IEEE default environment. The small fixture under [Tests](#tests) shows the
same behaviour.

### Proposal 1: errors that locate the inconsistency

Today `ObservableError::InvalidMoments` (`src/error.rs:34`) is a unit variant,
returned from about 40 places. Keep it for structural failures: non-finite values,
negative squares, and malformed counters. Add a variant for failed consistency
checks:

```rust
// src/error.rs
#[error("inconsistent histogram moments: {0}")]
InconsistentMoments(Box<MomentMismatch>),

/// Where in a histogram the inconsistent moments are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MomentLocation {
    Unknown,
    Bin(usize),
    Underflow,
    Overflow,
    InRangeTotal,
    IncludingFlowsTotal,
    DyadicNode(usize),
    BinPair { left: usize, right: usize },
}

/// Which consistency check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MomentCheck { Sum, Square, Product, Marginals, PartSum }

#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct MomentMismatch {
    pub histogram: Option<String>,
    pub location: MomentLocation,
    pub check: MomentCheck,
    pub samples: usize,
    pub entries: Option<usize>,
    pub mean: f64,
    pub co_moment: f64,
    /// The raw (reporting) value.
    pub actual: f64,
    /// The value implied by the centered state.
    pub expected: f64,
    /// `max(relative tolerance, absolute floor)` used by the comparison.
    pub tolerance: f64,
    /// Environment of the thread that ran the check; see Proposal 2.
    pub float_environment: FloatEnvironment,
}
```

`Display` should print everything needed to act on the error without a debugger.
For example:

```text
inconsistent histogram moments: histogram 'higgs_log_pt' bin 14 (7 entries in 2162
samples, mean -8.994327200490603e-155): raw sum of squares 3.7813662553697033e-302,
centered state implies 3.781361260393891e-302 (difference 4.99e-308, tolerance
1.16e-312); validating thread: IEEE default
```

Where to fill the fields (line numbers at `bedb753`):

- **Values and check.** `CenteredMoment::validate_raw` (`src/correlations.rs:520`)
  builds the mismatch with `Unknown` location and no histogram name. Do the same in
  `validate_product` (`:541`), `validate_marginals` (`:556`) and `validate_sum` (`:597`).
- **Location.** Add `ObservableError::at(self, MomentLocation, entries)`. It changes only
  `InconsistentMoments` and passes other variants through, so call sites stay
  `?`-chains. Call it where the index is known:
  - `HistogramDelta::validate` (`src/sparse.rs:317`):
    - bins at `:353`, with index `< bins` → `Bin`, `== bins` → `Underflow`, otherwise
      `Overflow`, as in `HistogramDelta::apply` at `:555`;
    - totals at `:363` and `:368`;
    - pairs at `:405`;
    - dyadic nodes at `:442`.
  - `HistogramSource::validate_moments` (`src/raw_updates.rs:440`), on the index loop
    and the total/aggregate loops.
  - `HistogramSource::validate_merged_moments` (`:393`) and `validate_merge` (`:543`).
- **Histogram name.** Add `ObservableError::in_histogram(self, &str)`, called at the
  bundle loops:
  - `ObservableBatchDelta::validate` (`src/sparse.rs:658`): iterate
    `definition.compiled.histograms` with keys instead of `.values()`;
  - `ObservableAccumulatorBundle::validate_delta` (`src/sparse.rs:1356`): the loop at
    `:1369` already has `name`;
  - `ObservableAccumulatorBundle::validate_raw_state` (`src/raw_updates.rs:644`);
  - the snapshot merges in `src/statistics.rs`, for example `:1827`.

Compatibility:

- `ObservableError` is not `#[non_exhaustive]`, so a new variant breaks downstream
  exhaustive matches. Add `#[non_exhaustive]` in the same release.
- `tests/statistics.rs:396` and `:495` match `Err(ObservableError::InvalidMoments)`;
  check which of those cases become `InconsistentMoments`.
- Errors are a cold path. Boxing keeps `Result<_, ObservableError>` the same size.

### Proposal 2: name the floating-point environment

These two probes need no `unsafe` and work on x86-64 and AArch64:

```rust
use std::hint::black_box;

/// Results below `f64::MIN_POSITIVE` are flushed to zero (x86 MXCSR.FTZ, AArch64 FPCR.FZ).
fn flushes_subnormal_results() -> bool {
    black_box(black_box(f64::MIN_POSITIVE) * black_box(0.5)).to_bits() << 1 == 0
}

/// Subnormal operands are read as zero (x86 MXCSR.DAZ; AArch64 FPCR.FZ does both).
fn reads_subnormals_as_zero() -> bool {
    black_box(black_box(f64::from_bits(1)) * black_box(2f64.powi(100))).to_bits() << 1 == 0
}
```

Keep the `black_box` around the product.

- Without it, LLVM rewrites the bit test into a floating-point comparison with 0.0.
  Under DAZ that comparison itself reads the subnormal as zero, so DAZ alone is
  reported as FTZ.
- We checked these four MXCSR values on x86-64, in debug and release builds:

  | MXCSR | Mode | FTZ probe | DAZ probe |
  | --- | --- | --- | --- |
  | 0x1f80 | IEEE default | false | false |
  | 0x9f80 | FTZ | true | false |
  | 0x1fc0 | DAZ | false | true |
  | 0x9fc0 | FTZ+DAZ | true | true |

Options, cheapest first:

1. **Report it.** Fill `MomentMismatch::float_environment` with the probe results of
   the thread that validates. This needs no protocol change. It explains failures at
   accumulation, but not failures where the receiving side validates on a clean
   thread.
2. **Detect it at the source.** Probe once per batch, in
   `EventProcessingRuntime::take_delta` (`src/runtime.rs:217`) or on the first
   `accumulate_sample` of a batch (`:195`). Return an error such as
   `ObservableError::FlushToZero { flush_to_zero, denormals_are_zero }`, unless the
   settings opt in. This turns silently biased moments into an immediate error at
   the place that causes them, and costs two multiplications per batch.
3. **Record it in the delta.** Add a flag to `ObservableBatchDelta`
   (`src/sparse.rs:623`), so a receiver can say "accumulated under FTZ". This changes
   the wire format and needs a `PROTOCOL_VERSION` bump. Only worth it if option 2 is
   rejected.

We recommend option 1 now. Option 2 is FeynKit's policy decision, but it is the one
we would want as users.

### Tolerance: keep rejecting

Accounting for FTZ means a floor of `N·f64::MIN_POSITIVE` instead of `N·2^-1074`. We
recommend not doing that by default:

- **It would make the check blind.** In the bin above the floor would be
  2162·2.2e-308 = 4.8e-305, which is 0.13% of the value. It would accept this case.
  But the floor exceeds the relative tolerance `64·ε·N·|x|` whenever
  |x| < `MIN_POSITIVE/(64ε)` ≈ 1.6e-294. Every square below that would then get
  only an absolute check.
- **FTZ is bias, not noise.** It drops contributions one way, and it also changes all
  other arithmetic on the thread: the integrand, the sampler and the event
  selection. The moment check is the only place where this shows up.
- **A tolerance cannot remove the thread dependence.** The same delta passes under
  DAZ and fails under the IEEE default, as shown above.

If users who run with FTZ on purpose need it, add an explicit opt-in, for example
`EventProcessingSettings { subnormals: Gradual | Flushed }`. It should select the
wider floor only when the probe confirms FTZ, and it should be part of the
definition id, so that deltas from both modes cannot be merged by accident.

Also state the current assumption in the public documentation of `validate_raw` and
`ObservableError`: moments must be accumulated with gradual underflow.

### Tests

1. **Unit test of the mismatch.** In `src/correlations.rs`, build a `CenteredMoment`
   from a few values (`from_value`, `padded`, `merged`) and pass `validate_raw` a raw
   square 10 tolerances off. Assert `InconsistentMoments` with `check == Square` and
   the expected `actual`, `expected` and `tolerance`. Then wrap it through
   `HistogramDelta::validate` and assert the location and histogram name.
2. **FTZ regression test**, x86-64 only, public API only. It uses five draws: three
   tiny weights in bin 1 of a four-bin histogram, and two empty draws.

   ```rust
   #[cfg(target_arch = "x86_64")]
   #[test]
   fn moments_accumulated_under_ftz_daz_are_located() {
       use feynkit_observables::*;
       use serde_json::json;

       /// Runs `f` on a new thread with `bits` ORed into MXCSR.
       fn with_mxcsr<T: Send>(bits: u32, f: impl FnOnce() -> T + Send) -> T {
           std::thread::scope(|scope| {
               scope
                   .spawn(|| {
                       let mut csr = 0u32;
                       unsafe {
                           std::arch::asm!("stmxcsr [{}]", in(reg) &mut csr,
                               options(nostack, preserves_flags));
                           let forced = csr | bits;
                           std::arch::asm!("ldmxcsr [{}]", in(reg) &forced,
                               options(nostack, readonly, preserves_flags));
                       }
                       f()
                   })
                   .join()
                   .unwrap()
           })
       }

       let settings = serde_json::from_value(json!({
           "quantities": {"x": {"type": "particle", "pdgs": [1], "quantity": "Px"}},
           "observables": {"h": {"quantity": "x", "x_min": 0.0, "x_max": 1.0, "n_bins": 4}},
       }))
       .unwrap();
       let definition = ObservableBundleDefinition::new(&settings).unwrap();
       let accumulate = || {
           let mut worker = definition.worker();
           for weight in [2.6e-158, 0.0, 1.2e-155, 0.0, 3.1e-156] {
               let groups = if weight == 0.0 {
                   vec![]
               } else {
                   let event = Event::<f64>::new(vec![], vec![[4., 0.3, 0., 0.].into()],
                       vec![], vec![1], weight.into(), Default::default()).unwrap();
                   vec![vec![event]]
               };
               worker.accumulate_sample(&groups, &1.0).unwrap();
           }
           worker.take_delta()
       };

       // Gradual underflow: valid.
       accumulate().validate(&definition).unwrap();

       const FTZ_DAZ: u32 = 0x8040;
       let flushed = with_mxcsr(FTZ_DAZ, accumulate);
       // Today the FTZ/DAZ thread accepts its own flushed moments...
       with_mxcsr(FTZ_DAZ, || flushed.validate(&definition)).unwrap();
       // ...and an IEEE-default thread rejects them, with no location.
       let error = flushed.validate(&definition).unwrap_err();

       // Proposed:
       let ObservableError::InconsistentMoments(mismatch) = error else { panic!("{error}") };
       assert_eq!(mismatch.histogram.as_deref(), Some("h"));
       assert_eq!(mismatch.location, MomentLocation::Bin(1));
       assert_eq!((mismatch.entries, mismatch.samples), (Some(3), 5));
       assert_eq!(mismatch.check, MomentCheck::Square);
       assert_eq!(mismatch.actual, 0.0); // every w² was below 2^-1022 and flushed
       assert!(mismatch.expected > 0.0); // N·mean² is subnormal but not zero
   }
   ```

   We ran everything before "Proposed" against `bedb753`, with the same settings,
   draws and MXCSR bits, and it passes as commented:
   - The FTZ/DAZ thread accepts the flushed delta.
   - An IEEE-default thread rejects it with `InvalidMoments`. The first entry that
     fails is bin 1: 3 entries in 5 samples, mean 3.0252e-156.
   - In that entry the raw sum of squares and `co_moment` are both 0, but
     `N·mean²` = 4.58e-311.
   - The in-range and including-flows totals are inconsistent in the same way.

   Only the assertions after "Proposed" are new. With option 2, the
   `with_mxcsr(FTZ_DAZ, accumulate)` step should itself return the new error.
3. **Probe test.** For each row of the table above, set MXCSR with `ldmxcsr` on a new
   thread and assert both probes. Check debug and release, because the problem
   described above appears only under optimisation.

### How to verify

- `cargo test -p feynkit-observables`.
- The FTZ regression test fails today at the `let ... else` and passes with
  Proposal 1.
- Reviewers can recompute the incident numbers in the table:
  `n = 2162.0; mean = -8.994327200490603e-155; co = 3.7796122473248024e-302;`
  `square = 3.7813662553697033e-302`. Then `expected = co + (mean*n)*mean`, and
  `tolerance = 64*ε*n*max(|square|, |expected|)` against the floor
  `n*f64::from_bits(1)`.

## Symbolica

### What fails

- **Defaults.** `CompileOptions::default()` (`src/evaluate/backend.rs:3214`) sets
  `fast_math: true`, `unsafe_math: true` and `compiler: "g++"`. The compile step
  adds `-ffast-math -funsafe-math-optimizations` (`:3305` for the printed command,
  `:3355` for the `Command`). Either flag makes GCC before 13 link `crtfastmath.o`.
- **Load sites.** Each compiled evaluator type opens its library with
  `libloading::Library::new`, and on failure retries with `./` prepended:

  | Line | Function |
  | --- | --- |
  | 1834 | `CompiledRealEvaluator::load` |
  | 2028 | `CompiledComplexEvaluator::load` (GammaLoop reaches it through spenso's `load_with_settings`) |
  | 2279 | `CompiledSimdRealEvaluator::load` |
  | 2598 | `CompiledSimdComplexEvaluator::load` |
  | 2934 | `CompiledCudaRealEvaluator::load` |
  | 3084 | `CompiledCudaComplexEvaluator::load` |

- **Effect.** The first load in a process runs the library's constructors on the
  calling thread. That thread stays FTZ/DAZ for the rest of its life, and so do the
  threads it creates later. This affects code unrelated to Symbolica.

### Proposed change

Add one helper next to `type L` (`src/evaluate/backend.rs:198`), and replace the
`match` at each of the six sites with `let lib = open_compiled_library(path.as_ref())?;`:

```rust
/// Open a compiled evaluator library without changing the caller's floating-point
/// environment.
///
/// GCC before 13 links `crtfastmath.o` into shared objects built with `-ffast-math`
/// (the default [`CompileOptions`]). Its constructor enables flush-to-zero and
/// denormals-are-zero on the thread that loads the library, and threads spawned
/// from it inherit both. That silently changes all later arithmetic of the host
/// program on that thread, not only the compiled evaluator.
///
/// # Safety
/// Loading a library runs its initialisers; see [`libloading::Library::new`].
unsafe fn open_compiled_library(path: &Path) -> Result<libloading::Library, String> {
    #[cfg(target_arch = "x86_64")]
    let saved = {
        let mut csr = 0u32;
        // SAFETY: STMXCSR stores the 32-bit control/status register.
        unsafe { std::arch::asm!("stmxcsr [{}]", in(reg) &mut csr, options(nostack, preserves_flags)) };
        csr
    };

    let lib = match unsafe { libloading::Library::new(path) } {
        Ok(lib) => Ok(lib),
        Err(_) => unsafe { libloading::Library::new(PathBuf::new().join("./").join(path)) }
            .map_err(|e| e.to_string()),
    };

    #[cfg(target_arch = "x86_64")]
    {
        const STATUS_FLAGS: u32 = 0x3f;
        let mut csr = 0u32;
        // SAFETY: as above; the restored value was read from this register.
        unsafe { std::arch::asm!("stmxcsr [{}]", in(reg) &mut csr, options(nostack, preserves_flags)) };
        let restored = (csr & STATUS_FLAGS) | (saved & !STATUS_FLAGS);
        unsafe { std::arch::asm!("ldmxcsr [{}]", in(reg) &restored, options(nostack, readonly, preserves_flags)) };
    }

    lib
}
```

Behaviour:

- **What is restored.** All control bits come back to their values before the call:
  FTZ, DAZ, rounding mode and exception masks. The six sticky status flags keep
  their values after the load.
- **When it matters.** Only the first load of a given library runs its constructors.
  Restoring after later loads is a no-op.
- **Why inline assembly.** Rust deprecated `_mm_getcsr`/`_mm_setcsr` because LLVM
  assumes the default environment, so the helper uses `stmxcsr`/`ldmxcsr` instead.
- **Effect on the evaluator.** It runs with gradual underflow, like any other code.
  `-ffast-math` code does not depend on FTZ for correctness. It is more accurate in
  the subnormal range, and can be slower when subnormals occur.
  - With MXCSR restored after the build, all seven failing packets from our incident
    evaluated and validated, on the loading thread, on spawned threads and on threads
    with the IEEE default.
- **Other targets.** On AArch64, the equivalent is to save and restore FPCR
  (`mrs {}, fpcr` / `msr fpcr, {}`, at least the FZ bit 24). We have not tested
  that. 32-bit x86 with SSE can reuse the x86-64 code under `target_arch = "x86"`.

Open questions for Symbolica:

- **Opt-out for FTZ.** Users who want FTZ inside the evaluator for speed would be
  better served by a scoped option, for example `CompileOptions::flush_denormals(bool)`.
  It would set MXCSR around each evaluation and restore it afterwards, instead of
  relying on a load-time side effect for the whole thread.
- **Compiler flag.** Passing `-mno-daz-ftz` on x86 is a complement, not a
  replacement. It is not accepted by every compiler Symbolica may invoke, and it does
  not cover libraries built elsewhere.
- **Warning.** `warn_if_library_changed` (`:201`) shows that load-time warnings are
  acceptable. Warning once when a load changed the control bits would tell users
  about affected libraries.

### Tests

- **Shim library.** Every GCC still ships the startup file; recent ones just stop
  linking it by default.

  ```sh
  echo 'int crtfastmath_shim_marker;' > shim.c
  gcc -shared -fPIC -o libftz.so shim.c "$(gcc -print-file-name=crtfastmath.o)"
  ```

- **Helper test.** Load the shim through `open_compiled_library` on a new thread and
  assert `mxcsr() & 0x8040 == 0`. Also assert that a missing path returns `Err`.
- **Control test.** In a separate process, because constructors run once per process,
  load the shim with plain `libloading::Library::new`. Assert `mxcsr() & 0x8040 != 0`,
  which shows the shim works.
- **Integration test.** Compile a small expression with the default options plus
  `CompileOptions::args(vec![<path to crtfastmath.o>])`, load it with
  `CompiledRealEvaluator::load`, and assert MXCSR is unchanged. We have not run this
  one.

This standalone version of the helper and the two unit tests passed on x86-64 with
the shim above:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    fn mxcsr() -> u32 {
        let mut csr = 0u32;
        unsafe { std::arch::asm!("stmxcsr [{}]", in(reg) &mut csr, options(nostack, preserves_flags)) };
        csr
    }

    fn shim() -> PathBuf {
        PathBuf::from(std::env::var("FTZ_SHIM").expect("FTZ_SHIM"))
    }

    #[test]
    fn helper_keeps_ieee_and_raw_load_does_not() {
        let after_helper = std::thread::spawn(|| {
            let lib = unsafe { open_compiled_library(&shim()) }.unwrap();
            let csr = mxcsr();
            std::mem::forget(lib);
            csr
        })
        .join()
        .unwrap();
        assert_eq!(after_helper & 0x8040, 0, "helper leaked FTZ/DAZ: {after_helper:#x}");
        assert!(unsafe { open_compiled_library(Path::new("/nonexistent/lib.so")) }.is_err());
    }

    #[test]
    fn raw_load_sets_ftz_in_a_fresh_process() {
        if std::env::var("RAW").is_err() {
            return;
        }
        let lib = unsafe { libloading::Library::new(shim()) }.unwrap();
        assert_ne!(mxcsr() & 0x8040, 0);
        std::mem::forget(lib);
    }
}
```

### How to verify

Run each test in its own process:

```sh
FTZ_SHIM=$PWD/libftz.so cargo test -- --exact tests::helper_keeps_ieee_and_raw_load_does_not
RAW=1 FTZ_SHIM=$PWD/libftz.so cargo test -- --exact tests::raw_load_sets_ftz_in_a_fresh_process
```

Both pass (libloading 0.9.0, gcc 15.2, x86-64).

To check whether a given library changes the environment when loaded:

```sh
python3 -c 'import ctypes, sys
x = float("1e-310")
ctypes.CDLL(sys.argv[1])
print("FTZ/DAZ after load" if x * 0.5 == 0.0 else "IEEE after load")' path/to/lib.so
```

- With the shim this prints `FTZ/DAZ after load`. With the same source built with
  `-ffast-math -O2` and no explicit `crtfastmath.o`, gcc 15 prints `IEEE after load`.
- Unstripped libraries also show the marker in
  `readelf -sW lib.so | grep -E 'crtfastmath|set_fast_math'`. Stripped libraries
  hide it, so the load test is the reliable check.
