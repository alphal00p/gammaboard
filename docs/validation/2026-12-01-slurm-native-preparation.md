# Slurm native preparation and main compatibility — 2026-12-01

The review image was built from `6d5b34ed`, based on main `f7f9328a`, on UBELIX.
The changes package native preparation tools and add operational tests; they do
not change application protocols, database migrations or the process SDK.

## Validation

| Check | Result |
| --- | --- |
| FORM 5.0.0 release checksum and execution | Passed |
| Image build and publication, job `24235530` | Passed in 3m10s after dependency caches were populated |
| Native showcase generation and evaluator construction | Passed inside the image |
| External SDK/NumPy sampler image | Completed 32 samples; initialization, generation, checkpoint notification and process exit recorded |
| Original main loading a candidate-generated physics state | Passed |
| Main control/sampler with candidate evaluator, job `24236589` | Completed 1024 samples and shut down successfully |
| Full NLO state preparation in the same job | Produced 104 libraries and 74 observable definitions; main's evaluator probe passed |
| Existing GLNIS provider image, job `24239197` | Completed 256 NLO inference samples in 46 seconds, entirely inside a Slurm allocation |
| Local backend/sampler with UBELIX evaluator, job `24239661` | Completed 256 NLO inference samples through SSH database forwards; both sides used current main |
| Hybrid dashboard output | Returned all 74 observables, including distinct same-title names; dashboard HTTP returned 200 |
| Slurm helper/script tests | 86 passed |
| Preparation-helper Rust tests | Six passed, including a new bundled-card command regression |

The image build's initial physics test found two stale settings in the bundled
showcase card: an obsolete graph-grouping option, and a top-width change after
generation. The card now uses ungrouped graphs and sets the intended model
parameters before generating threshold counterterms. No GammaLoop source was
modified.

The hybrid check used the released main image (`f7f9328a`) for PostgreSQL, control
and sampling, and the candidate image (`6d5b34ed`) for evaluation. Both reported
database model 8 and the native Symbolica/GammaLoop features. The test uses a
fresh, unbound instance; deployment/build identity fencing remains unchanged.

The subsequent cross-site test used main `f7f9328a` on both sides: the Nix build
for the local PostgreSQL client, control service and sampler worker, and the
original main image for the Slurm evaluator. It evaluated one NLO graph group
with the local Python process sampler in CPU eager mode. The all-cluster test
used the existing provider-owned GLNIS image instead. Both used a small fresh
flow with training disabled, 256 samples, and the same seed; their real/imaginary
means and uncertainties matched exactly. These are execution checks, not
trained-model or throughput benchmarks.

The local database required SCRAM authentication and listened only on loopback.
Two reverse SSH forwards connected it through a login node to the allocated
evaluator node. UBELIX's internal key accepted login-node sources; initial
compute-to-login attempts failed, so the second connection was initiated from
the login node. No SSH restrictions were changed. The final evaluator job exited
successfully after application shutdown; all test services and forwards stopped.

## Reproduce

```bash
python3 -m pytest -q ops/slurm/tests
cargo test --locked --example prepare_gammaloop_custom
python3 ops/slurm/slurm.py build gammaboard
```

After a successful image build, run inside an allocation:

```bash
bash ops/slurm/jobs/hybrid-smoke.sh /path/to/main.sif /path/to/candidate.sif /shared/project/fresh-test
```

The [Slurm guide](../../ops/slurm/README.md) describes state generation, external
provider entry points and their bind paths. Build directories retain the image
metadata, FORM pin, smoke logs and separate provider fixture image. Preparation
attempts retain their card, image/card hashes, build identity and exit status.

## Scope

Cross-site database connectivity was exercised with one evaluator allocation.
GPU passthrough, training, and long-running recovery were not exercised. Python
sampler dependencies stay in provider images; no PyTorch or general Python
environment was added to the GammaBoard image. The optional standalone GammaLoop image's
feature flag was corrected and its recipe tested, but that separate image was
not rebuilt in this validation.
