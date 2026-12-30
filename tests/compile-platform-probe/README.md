# Start times of compiled programs on macOS and Windows

Run by `.github/workflows/compile-tests-probe.yml`, or part by part on a disposable machine with `probe.sh`. It installs packages and downloads Nodes, so it refuses to run anywhere else.

| Part | What it does |
| --- | --- |
| `build` | Builds Nub before the change and with it, and the tests. |
| `tests` | Runs the tests of the launcher and of `nub-core`, and the unit and integration tests of `nub compile`. |
| `tests-before` | Runs the unit and integration tests of `nub compile` as they were before the change. |
| `fixtures` | Runs `tests/compile-augmentation`, also with `--smol`. |
| `kit` | Compares what programs do with their child processes under Node and compiled, in every shape. |
| `kit-before` | The same for the two programs in it that start no child process, with Nub before the change. |
| `unpacked` | Checks the cache of an executable that unpacks Node: the note about the boot, damaged files, files in use and leftovers. |
| `time` | Times first and later starts, on Windows also with Defender turned on. |
