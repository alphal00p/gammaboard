# Studies

Each folder is one self-contained numerical study of GammaBoard: it runs an
experiment on GammaBoard itself and regenerates the numbers, tables and
figures quoted elsewhere, for example in a paper. A folder holds its own
configurations, scripts, tests and the recorded data of the published run.

A study is reproducible at the source revision recorded in its
`provenance.json`. Studies are not rerun in CI; FastSecDec has a manually
started workflow.

| Folder | Result |
| --- | --- |
| [tetrahedron](tetrahedron/README.md) | Variance and error calibration of output-space stratification |
| [fastsecdec](fastsecdec/README.md) | Laurent coefficients of two sector-decomposed integrals against analytic values, through an external FastSecDec worker |
