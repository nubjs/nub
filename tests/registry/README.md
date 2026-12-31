# Offline test registry

A [Verdaccio](https://verdaccio.org) registry served from the committed `storage/` directory, with no uplink. Integration tests and the per-PR conformance fixtures resolve from it instead of registry.npmjs.org, so they run without network access and see the same packuments on every run.

## Run the tests against it

On CI or the disposable builder only, never a developer machine: the registry serves real third-party packages, so `start.bash` refuses anywhere else (`tests/lib/host-guard.sh`). It runs the Verdaccio pinned in this directory's `package-lock.json` and never installs one globally.

```sh
(cd tests/registry && npm ci)         # the pinned Verdaccio, as CI installs it
source tests/registry/start.bash      # sets NUB_TEST_REGISTRY once the registry serves
cargo test -p nub-cli
stop_registry
```

A test that needs the registry fails without one there, since a skipped test reports a pass. `NUB_TEST_REGISTRY=none` skips it instead, and so does a developer machine. CI's `Test` legs for Node 24 start the registry on Linux, Windows, and macOS, and the other Node versions run with `none`. Network tests whose packages are not seeded stay `#[ignore]` and still talk to registry.npmjs.org — run those with `-- --ignored` and `NUB_TEST_REGISTRY` unset.

The conformance tight set uses the same variable: `NUB_TEST_REGISTRY=http://localhost:4874 tests/conformance/run.sh <nub> <fixtures…>`.

## Add a package

Every seeded version is checked against Socket's malware API first, so seeding needs `SOCKET_API_KEY`. Seeding downloads from npm, so `seed.mts` and `resolve-fixtures.mts` also run only on CI or the disposable builder.

```sh
cd tests/registry && npm ci
node seed.mts $(node resolve-fixtures.mts <fixture>…)   # or: node seed.mts <name>@<version>…
node scan.mts                                            # re-check everything in storage/
```

Commit the new files under `storage/`. Seeding keeps each version's original publish time, so release-age gates behave as they would against npm. A version whose `os`/`cpu` exclude linux-x64, linux-arm64, and darwin-arm64 is seeded as a packument without its tarball: the package managers only read its metadata to record a skipped optional dependency. That leaves a Windows binary out too, so a test that installs a platform binding serves a small one from its own registry, as `lockfile_linking.rs` does.

`npm test` here runs the scripts' own unit tests.
