# When an install script runs again

An install script can load everything its package depends on. So one version can come out of its build differently in two projects, and a package manager that keeps builds has to know where it may use one again.

Here `lib` has an install script and depends on `dep`, which depends on `deep`. Measured on Linux with Node 26, with pnpm 9.15.9, 10.34.10, 11.29.1, and 12.30.1, and with npm 11.21.3.

## What pnpm and npm do

Where `lib` is installed anew, pnpm takes a build from its store only if it was made with the same packages, however far down. Where `lib` is still in place, it depends on the layout.

| What changes | pnpm, isolated | pnpm, global virtual store | pnpm, hoisted | `npm install` |
| --- | --- | --- | --- | --- |
| The version of `deep` | Keeps the build | Builds again | Keeps the build | Keeps the build |
| The version of `dep` | Runs the script over the old build | Builds again | Keeps the build | Keeps the build |
| `node_modules` is gone, or it's another project | Goes by all of them | Goes by all of them | Goes by all of them | Builds, as npm has no cache |

`npm ci` starts without `node_modules`, so it always builds.

pnpm files a build that ran over an old one like any other, and the next project with the same packages gets it.

## What Nub does

A package that is put in place anew gets a build made with exactly what it is linked to. In a layout with links that is the rule for every change, and a hoisted package that stays in place keeps its build.

| What changes | Isolated, shared store | Isolated, in the project | Hoisted |
| --- | --- | --- | --- |
| The version of `deep` | Builds again | Builds again | Keeps the build |
| The version of `dep` | Builds again | Builds again | Builds again |
| `node_modules` is gone, or it's another project | Goes by all of them | Goes by all of them | Goes by all of them |

[[vendor/aube/crates/aube/src/commands/install/mod.rs#GraphHashing]] hashes a package with all that it is linked to, the patches, and the engine of each package that is built. The shared store names a package's folder by that hash. The cache in `side-effects-v1` files a build under it as well, together with the files that the package had before ([[vendor/aube/crates/aube/src/commands/install/side_effects_cache.rs#SideEffectsCacheEntry#path]]).

An install links more than the lockfile says, for example what the compatibility database knows of a package. So it records the hash of each package that may be built ([[vendor/aube/crates/aube/src/commands/install/mod.rs#BuildKeys]]), and `nub rebuild` files its builds under that. The next install gets what a rebuild made, even after `node_modules` was removed.

The marker beside a package says for which engine it is built, and nothing of its links. An install replaces a folder in the project if anything below the package changed, and the marker goes with it. An install of a part of the tree (`--prod`, `--filter`) can't tell what changed below, so it leaves the folder and changes its links. It then removes the marker of a package that a link leads elsewhere for ([[vendor/aube/crates/aube-linker/src/materialize.rs#build_marker_path]]), and the script runs over the old build, as under pnpm.

A project of the workspace or a `file:` folder counts by its path and version, since its files can change at any time.

## Changelog

Revision history.

- 2026-12-25 — Initial publication.
