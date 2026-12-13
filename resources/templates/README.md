# Dashboard catalog

`runs/` is the single source for bundled dashboard run templates. The dashboard
offers a searchable folder picker for TOML files in `runs/`, `tasks/`, and `nodes/`.
Templates are identified by their relative paths; saving `folder/name.toml` creates
missing folders. Hidden entries and each template root's `support/` helper tree
are omitted from the picker. Child-run references retain their existing resolution.
`runs/support/` contains referenced child cards and runtime assets. See the
[catalog and prerequisites](../../docs/quickstart.md#default-examples).

`tasks/` contains generic snippets to append to an existing run. `nodes/` contains
local worker-launch presets; deployment profiles may supply their own node cards.

A template is a recipe, not an existing run. Creating a run records its effective
definition in the database. Editing the template does not change existing runs,
and starting a server does not automatically create the showcase.

The local server reads these files through its resource root. UBELIX installs a
portable subset of this same run catalog and its own worker presets into the
workspace. Workspace copies are editable and are not refreshed by a Git pull;
use `install-examples` or reseed the template directory as described in the
[UBELIX guide](../../ops/slurm/README.md#update-and-maintain).

`tetrahedron-native.toml` and `tetrahedron-unstratified.toml` form a matched pair:
1D input, the same three-component curve, equal training/inference budgets and
independently trained Havana proposals. `tetrahedron-process.toml` evaluates the
same function through Python with a uniform proposal.
