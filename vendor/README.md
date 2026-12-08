# Locally patched dependency

`tract-linalg` is the published crates.io source for [version 0.23.11](https://crates.io/crates/tract-linalg/0.23.11).
Its Windows cache probe uses `GetLogicalProcessorInformation` instead of
launching `wmic.exe`, which can flash a console during login model warm-up.
Other platforms retain the upstream cache probes.

Remove the workspace patch and this directory once a tract release no longer
launches WMIC. The upstream licenses are included with the source.
