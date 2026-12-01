# Prepare a custom GammaLoop state

Runs a runcard using GammaBoard's pinned GammaLoop library.

```text
just prepare-gammaloop-custom --card CARD [--cwd DIR] [--command COMMAND] [--output DIR] [--check]
```

- `--cwd`: working directory for all relative paths. Defaults to the calling
  directory; `just` starts recipes in the repository root.
- `--card`: required runcard path, relative to `--cwd` or absolute.
- `--command`: optional GammaLoop command after the card's top-level commands.
  Named blocks are invoked with `run BLOCK`.
- `--output`: overrides `[cli_settings.state].folder`. If neither is specified,
  GammaLoop defaults to `./gammaloop_state`.
- `--check`: validates syntax and prints resolved paths without executing commands.
  Imported files and physics generation are not checked.

The output directory must not exist. Normal completion saves the final state,
including changes after any intermediate saves. Explicit `quit -n` skips this save.
Native quit behavior is retained without entering the interactive REPL.
Explicit export paths within commands are not rewritten.

Built-in JSON models are bundled; custom model paths resolve under `--cwd`.
UFO imports require GammaLoop's optional `ufo-import` feature, which is not enabled.
