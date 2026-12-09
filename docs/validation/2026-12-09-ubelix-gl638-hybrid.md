# Hybrid GL638 validation on UBELIX, 9 December 2026

Four runs completed with the controller, PostgreSQL and the companion process sampler on itphlies, and GammaLoop evaluators in UBELIX Slurm allocations. One pair used SSH socket forwarding, the other direct TCP. Each run covered one GL638 map: LMB multichanneling or advanced mappings. Each trained for one step on 64 draws, restored the sampler from the completed training task and evaluated 64 inference draws. Both tasks used `gammaloop` accumulators. These sample counts exercise deployment and handoff, not physics convergence.

The controller and evaluator image both reported `0.3.0:cf9fd6f87cb2a44d1383ac90a1d0539865ce9c76:symbolica,gammaloop`, database model 21. The image SHA-256 was `a1a91071000967db60f22f259358e8a7a0f70986de75d3ba61a5f5bd77f7a34a`. Build job `24762994` passed the image's native-state probe and service/worker smoke test. Jobs ran on the `paygo` account with QoS `job_cpu` on `epyc2`.

## Workspace and states

The workspace checkout was fast-forwarded on the branch. Its `slurm.toml` moved from `gratis` to `paygo` and gained the project `wckey`; the previous file is `slurm.toml.gratis-20261209`. The companion's example tree at revision `ccd5a1c60b3ee0b85b0897ff167b2d7feab8e5aa` replaced the installed copies:

- `resources/states/gammaboard_nis/`: cards and `graphs/GL638.dot`;
- `resources/templates/runs/gammaboard_nis/`: run templates. These had not been installed before. Their sampler commands were set to the absolute local executable.

The previous state cards and the hybrid smoke cards are archived under `GB_WORK/artifacts/examples-replaced-20261209/`. New smoke cards in `resources/templates/runs/hybrid/` are generated from `gammaboard_nis/epem_a_ttxh/epem_a_ttxh_NNLO_GL638.toml`. They change only the name, placement requirements, sampler executable, state folder and budgets (CPU, eager execution, small network). The advanced card also carries the override described below.

| Map | Preparation job | State below `resources/states/gammaboard_nis/epem_a_ttxh/NNLO/GL638/` | State revision |
| --- | ---: | --- | --- |
| LMB | 24762739 | `state_lmb` | `beee771bd19d2044d350a56fb69a62c30ec61ac27dc55d1e6cfa8b27b34a42b7` |
| Advanced | 24762740 | `state_advanced` | `c137cc0638c3acc09688bda35c8c1ce3506758df880dd4ab50296f09196f05c6` |

Both preparations ran `run generate` with `GB_RESOURCE_MOUNT=/gb-resources` in about two minutes on 16 CPUs. They used the image from the preceding build at `39b26f0c` (SHA-256 `95b125411a203510c0e756c617251b9f205f0f22d8f12f55d76fd049340a947b`). It has the same GammaLoop dependency as `cf9fd6f8`. Both states are format 27 with schema-5 metadata. The local controller read their metadata through the read-only `/shared/itp_localunitaritydata` mount, which it listed as its resource and template root. No state was generated locally.

## Runs

| Transport | Evaluator allocation | Map | Run | Training / inference | Inference real | Inference imaginary |
| --- | --- | --- | ---: | --- | ---: | ---: |
| Direct TCP | `bnode003`, job 24763101 | LMB | 4 | gammaloop / gammaloop | −9.52e−5 ± 1.02e−4 | −1.44e−4 ± 1.07e−4 |
| Direct TCP | same allocation | Advanced | 5 | gammaloop / gammaloop | −4.83e−7 ± 3.46e−7 | −8.04e−8 ± 1.01e−7 |
| SSH socket | `bnode003`, job 24763621 | LMB | 6 | gammaloop / gammaloop | identical to run 4 | identical to run 4 |
| SSH socket | same allocation | Advanced | 7 | gammaloop / gammaloop | identical to run 5 | identical to run 5 |

Each allocation ran two evaluators with two CPUs each. Performance records attribute evaluation to the two Slurm workers and sampling/aggregation to `local-sampler-1`. Every task completed 64 samples. Each published task carries the 19 process histograms. The installed `glnis-gammaboard-sampler` wrote one checkpoint per run under the controller's `paths.state_dir`. Both transports produced bit-identical estimates for each map. Exploratory runs 1 and 3 used SSH with the `39b26f0c` image (job 24762770, `bnode006`) and produced the same values as runs 6 and 7. Workers were stopped through GammaBoard. Each allocation then exited with status 0, and the SSH helper exited 0 and removed its login-node socket directory.

**SSH.** The local helper reused one password-authenticated control master to `submit03` through `--control-path`. The relay ran on the login node with its system Python 3.9 and reached compute nodes using the account's internal key. The worker config was `ops/hybrid/worker.ssh.toml` unchanged.

**TCP.** The managed instance listened on `127.0.0.1,130.92.184.209`. A short `srun` on `bnode003` showed route source `172.18.13.13`. Rules above the launcher's appended `samenet trust` line rejected the host's own `/24` and admitted only `hostssl gammaboard_db gb_evaluator 172.18.13.13/32 scram-sha-256`. Connections from the institute subnet were refused with and without TLS. `gb_evaluator` is a login role without superuser, holding the grants listed in the [hybrid guide](../../ops/hybrid/README.md#alternative-transport-direct-tcp). A seven-day private CA signed a P-256 server certificate for the IP. Workers used `sslmode=verify-full`, with `HYBRID_AUTH_DIR` in a 0700 home directory. PostgreSQL recorded four worker connections from `172.18.13.13` over TLS 1.3. The worker job was pinned to the authorized node with `--nodelist`.

## Findings

- **Controller abort on GammaLoop metadata (fixed in `cf9fd6f8`).** Validating a card with `runtime_overrides` initialized Symbolica in the service without a license. Another of the same Unix user's processes was using Symbolica at the time, so the restricted mode aborted the whole service ("Cannot start another restricted Symbolica thread"). Metadata inspection now activates the bundled license first. The service then validated and created the same card while the competing process was still running.
- **Advanced card channel weight.** Companion `ccd5a1c` sets `sampling_channel_weight = "ose"` in the advanced card. The 8 December correction had `"map_density"`. Run 2 failed at warmup: `channel 'lu_cut_0': channel_weight='ose' requires around='lmb(...)'`. The source card was left unchanged. The smoke cards set `runtime_overrides = { sampling = { sampling_channel_weight = "map_density" } }`, which does not require regenerating the state. Runs 3, 5 and 7 completed with it.
- **Observable moments.** The subnormal-moment rejection recorded on 8 December did not recur. The pinned FeynKit includes an absolute rounding floor in its square check. Both maps accumulated observables in training and inference.
- **Site details.** UBELIX `paygo` requires a project WCKEY (`slurm.toml` `wckey`, or `--wckey` for direct submissions). `prepare-state.sbatch` writes its record with the submitting shell's `python3`, which must be 3.11+; load the Python module before `sbatch`. Passing `-M` together with `-o ControlMaster=yes` made the control master ask for confirmation, so it refused commands; OpenSSH then fell back to new logins. After that burst, `submit02` refused new connections from itphlies while the other login nodes did not, so this test used `submit03`.

The local instance, cards, logs and per-run JSON are under `artifacts/ubelix-hybrid-20261209/` in the controller checkout. They are not committed; the `tls/` directory there is private.
