# Prepare GammaLoop states

From the repository root:

```bash
just prepare-gammaloop resources/states/showcase/gg_hhh
```

This generates the bundled example using GammaBoard's pinned GammaLoop dependency.
The output argument is optional and defaults to the path above. The helper requires
the `gammaloop` build feature and refuses to overwrite an existing output directory.

For a custom runcard:

```bash
just prepare-gammaloop --cwd resources --card states/my-process/run.toml --command 'run generate'
```

- `--cwd DIR`: working directory for the card and all relative GammaLoop paths;
  defaults to the repository root when invoked through `just`.
- `--card FILE`: custom runcard, relative to `--cwd` or absolute. Without it,
  the helper uses the bundled example and runs `run generate`.
- `--command COMMAND`: command after the card's top-level commands. Custom cards
  containing only named blocks need an explicit `run BLOCK` command.
- `--output DIR`: override the output path, relative to `--cwd` or absolute.
  Custom cards otherwise use `[cli_settings.state].folder` (GammaLoop defaults to
  `gammaloop_state`). The positional output argument is for the bundled example.
- `--check`: validate card/command syntax and print resolved paths without running
  generation. It does not check imported files or physics generation.

Normal completion saves the final state, including settings changed after an
intermediate save. Explicit `quit -n` skips the final save. Export paths inside
commands are not rewritten. Built-in JSON models are bundled; custom model paths
resolve under `--cwd`. GammaLoop's optional UFO import feature is not enabled.

After saving, the helper writes `gammaboard.provenance` into the state: the
compiler's name and version, each integrand's compile command and flags, and a
scan of the integrand libraries for `crtfastmath.o`. It prints a summary of these.
When GCC before 13 compiled with fast-math flags, it also prints a warning: those
libraries switch every thread that loads them to flush-to-zero. Install GCC 13 or
later, or let GammaBoard restore the environment, which it does but which other
hosts might not. A failed recording is reported but does not fail the preparation.
See [compiler provenance](../../docs/gammaloop-observables.md#compiler-provenance-and-the-floating-point-environment).

The recipe runs the single Cargo example `prepare_gammaloop`.

`generation.toml` is a **GammaLoop generation recipe**, embedded by `main.rs`.
The helper generates the native gg → HHH fixed pentagon (upstream GL15) amplitude and observable definitions
used by the [four-phases run](../../resources/templates/runs/gammaloop-four-phases.toml).
It does not create GammaBoard database records, launch workers or start a server.

The state directory must be available under the configured resource roots of
every worker running that example. See the [setup guide](../../docs/quickstart.md#default-examples)
for the physics configuration and the illustrative target-uncertainty values.
