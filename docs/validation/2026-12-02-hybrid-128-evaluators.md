# Hybrid operation with 128 evaluators

Observation on 2 December 2026, with native control/PostgreSQL and six native
sampler workers on itphlies, plus 128 evaluator processes on UBELIX. No tuning,
worker allocation or application code was changed during measurement.

The evaluators occupied eight Slurm array allocations of 16 CPUs and 64 GB each,
spread across five compute nodes. Each evaluator advertised one CPU and used
single-threaded library settings. Local GammaBoard was revision `8d53b8dc`; the
cluster image was `3f895e89`, with database model 8 and the same pinned GammaLoop
revision. The native and cluster states were generated for their respective
runtimes. Local Python samplers used their existing venv entry point.

## Measurement

Counter differences cover **22:56:51–23:03:29 CET**, a 397.38-second interval.
Only matching worker/run/epoch pairs with advancing clocks were included: 128
evaluators and six samplers. A separate five-minute dashboard request agreed
with the counter calculation and reported fresh telemetry for all 134 workers.

| Metric | Observation |
| --- | --- |
| Evaluator compute wall time | 90.51% |
| Evaluator I/O wall time | 7.70% |
| Evaluated samples per second | 7,342 |
| Accepted samples per second | 7,314 |
| Completed batches in the interval | 22,542 |
| Mean completed batch size | 129.4 samples |
| Mean batch evaluation time | 2.043 seconds |
| Recorded fetch wait on completed batches | Zero |
| Recorded blocking submission wait | 6.7 ms across the entire evaluator fleet |
| Mean asynchronous result submission duration | 141 ms per batch |
| Sampler compute / I/O wall time | 1.69% / 31.75% |

The small evaluated/accepted-rate difference includes batches still in flight and
asynchronous reporting. Active child queues held ready work; no failed queued
batches were present in the sampled queue counters. No worker warning/error logs
were recorded in this interval. PostgreSQL reported no new deadlocks.

Compute and I/O are independently occupied wall-time intervals and may overlap.
The negligible exposed waits show that prefetching and asynchronous submission
were effective. The remaining non-compute time cannot be attributed entirely to
SSH: assignment checks, claim reconciliation, telemetry publication, scheduling
and other work occur around batches. Existing counters do not fully partition
that remainder. A submission's full duration is not its exposed blocking cost.

## CPU and network observations

A separate roughly 45-second process sample, taken inside the counter window,
found:

| Process group | CPU use |
| --- | --- |
| 128 evaluator processes | 110.4 CPU cores in aggregate; 86.3% of one core per evaluator on average |
| Local SSH master carrying the shared first leg | 84.6% of one core |
| Login-node SSH server for that first leg | 71.9% of one core |
| Eight login-to-compute SSH clients | 39.3% of one core in aggregate |
| Local PostgreSQL process family | About 3.73 cores in aggregate |

These are OS CPU samples over a shorter window, not the dashboard's wall-time
metric. Per-node evaluator CPU means ranged from 84.6% to 91.2%. This is an
observation of the allocated fleet, not a native-only scaling baseline.

The shared first-leg TCP connection received **57.23 MiB/s** from the cluster and
sent **0.72 MiB/s** toward it. Only 88 additional retransmitted bytes were observed
in that sample. Point-in-time RTT readings were 0.52 and 6.68 ms; these two values
are not a latency distribution.

Six sampled completed result records contained **1.17–1.21 MB of observable JSON**
each, for batches of 32–207 samples. Input payloads were 2.7–17.0 kB. Training-value
payloads were absent. The JSON sizes are PostgreSQL's rendered text representation,
not exact SSH wire sizes; the separate socket counters measure encrypted transport.
The workload retained 74 observables, so repeated per-batch histogram state
accounts for a substantial return stream. Model weights remain local and are
not sent to evaluators.

## Database and connection setup

There were 574–576 database connections against a configured maximum of 640.
Most were idle pool connections waiting for their clients. The two activity
snapshots showed no lock waits; they do not exclude brief waits between samples.
The database handled roughly 2,293 committed transactions per second during the
counter interval. No new deadlocks were recorded.

Private Unix-socket forwards connected the existing managed database to each
allocation. Socket directories were owner-only; PostgreSQL's local authentication
policy was unchanged. The compute sockets were bound at `/gb-db`, with the URL
`postgresql://postgres@localhost:5400/gammaboard_db?host=/gb-db`. Each allocation
had a separate second forward, while all allocations shared one local-to-login
SSH transport. The [hybrid instructions](../../ops/hybrid/README.md) include the
private-socket workflow and the direct TCP setup.

## Implications

The fleet sustained useful evaluation with little exposed fetch/submit waiting.
It was not starved by sample generation during this interval. The shared SSH
process already consumed much of one core, so further scaling should measure
that process rather than assuming the tunnel has ample spare capacity.

The next low-impact experiment is a longer adaptive batch-duration target,
such as 5 seconds, to reduce repeated result payloads and per-batch coordination.
This trades some scheduling/drain responsiveness for lower communication overhead.
If the first-leg SSH process then limits scaling, independent transports per
allocation or a more compact result representation are separate experiments.
Neither change was applied to the running campaign.

Raw observations and analysis scripts are retained under
`state/itphlies/native-hybrid-setup/` in the measurement checkout:
`performance-{start,end}.json`, `performance-analysis.json`,
`campaign-overview-5min.json`, `cpu-network-{local,login}.json`,
`cpu-evaluators.json`, and `batch-wire-size-sample.json`.

## Direct TCP follow-up recorded on 7 December 2026

The earlier setup guide recorded successful network checks from compute and submit
nodes to itphlies (`130.92.184.209:5400`). A subsequent Symbolica run completed
1,024 samples with a local sampler and an evaluator on `bnode002`
(`172.18.13.12`), without SSH forwarding. The test worker and allocation stopped
cleanly. The note did not record exact service/image hashes for that follow-up;
it is not compatibility evidence for the subsequent observables migration.

That deployment used `172.18.13.0/24` for compute traffic and `130.92.20.0/26` for
optional submit-node access. Only database port 5400 was tested. These are the
recorded site's addresses, not ranges to copy into a different deployment's
firewall or PostgreSQL configuration. The current [hybrid guide](../../ops/hybrid/README.md)
requires checking the actual source network and authentication policy.
