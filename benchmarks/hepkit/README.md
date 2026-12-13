# GammaLoop pipeline smoke

One complete GammaLoop task on a private deployment, with a fixed replay stream
in place of an adaptive sampler. `python -m benchmarks smoke` runs
[`smoke.py`](smoke.py); `baseline` doesn't run it. It shows the pipeline still
runs, nothing about performance.

It needs only the orchestrator's binary snapshots and the gg → HHH state from
`prepare_gammaloop`. It builds a one-arm root (`candidate`): links to the
snapshotted `gammaboard`, `gb` and `gammaloop_process`, the state's descriptor
from `gammaloop_process --describe`, and the seed-1729 replay stream. Then it runs
one task through `run.task`: 2,048 samples, one evaluator, fixed 512-sample
packets and two 1,024-sample feedback windows with a periodic checkpoint between
them.

| File | Role |
| --- | --- |
| [`setup.py`](setup.py) | Draws the replay stream: uniform conditional branches and coordinates |
| [`replay.py`](replay.py) | Process sampler that serves the stream (feedback barriers, no adaptation) |
| [`run.py`](run.py) | Run card, per-arm environment, the task itself and its result check |
| [`observe.py`](observe.py) | CPU accounting for workers, service and PostgreSQL; checkpoint events |
| [`packets.py`](packets.py) | Packet coverage summary |
| [`verify.py`](verify.py) | Clean teardown, replay input hash and checkpoint boundaries |

The paired main-versus-candidate study this was built for (FeynKit observable
migration, protocol 3) is removed; its figures are carried over in
[the baseline](../../docs/baseline.md) and its code is in git history up to
`f553f6bd`.
