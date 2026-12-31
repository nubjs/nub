# What happens to a package made for another machine

A package says in `os`, `cpu` and `libc` where it runs. Every package manager leaves out an optional dependency whose `os` or `cpu` doesn't fit. For a required one their answers differ.

Measured on Linux with small packages for AIX, for ARM, for musl and for "not Linux", on npm 11.21, pnpm 12.30, Bun 1.3.14 and 1.5.0, and Yarn 1.22, 3.8, 4.0 and 4.19: as a dependency of the project, of a workspace member, below another package, and as a peer the project requires; fresh, from a frozen lockfile, and after another package is added.

## A required package

Nothing here depends on the section it is in. A peer counts as soon as the package manager installs it, which Yarn doesn't do.

| Package manager | A required package for another `os` or `cpu` | For another `libc` |
| --- | --- | --- |
| npm | Refuses the install (`EBADPLATFORM`) | The same |
| pnpm | Installs it like any other | The same |
| Yarn 1 | Refuses the install | Installs it, as it doesn't know the field |
| Yarn 2 and later, in `node_modules` | Leaves it out | The same |
| Yarn 4 with `nodeLinker: pnpm` | Installs it, and skips its build | The same |
| Bun | Leaves it out | Installs it |

What only a package that is left out needs goes with it, and so do its commands. The install succeeds, and the lockfile records the package like any other, for the machines where it runs.

Yarn 2 and later go by the `conditions` in their lockfile, which a folder, an archive, a tarball address and a portal have as well. A link has none and is always there.

Bun goes by `libc` for optional dependencies alone, and only from 1.5.0's lockfiles, as 1.3.14 doesn't record it. It has a platform for registry packages only: a folder, an archive or a tarball address is installed whatever its `package.json` says. Its lockfile has no `os` for such a package. It would obey one, though, so writing it there takes a required folder away.

An `engines.node` that doesn't fit never keeps Bun or Yarn 2 from installing a required package.

## An optional package in pnpm's lockfile

pnpm marks in the `snapshots` of its lockfile what only optional dependencies need, with `optional: true`. pnpm 10 leaves a package for another machine out only if it has that mark, and installs it otherwise. pnpm 12 leaves it out either way.

npm, Yarn and Bun lockfiles reach pnpm's format through [[vendor/aube/crates/aube/src/commands/install/resolve.rs#backfill_imported_graph]]. It ends with the passes that a resolve ends with, so a converted lockfile has the same `snapshots` as one that pnpm writes for the project.

## A lockfile that doesn't say where a package runs

Yarn 1's lockfile and version 1 of npm's have no `os`, `cpu`, `libc` or `engines` for a package, and no peers. npm 5 and 6 wrote version 1.

npm 10.9, 11.21 and 12.2 ask the registry for the metadata of every package then, and warn that the lockfile is old. They leave out an optional package for AIX and one whose `engines.node` rules this Node out, measured on Linux. Yarn 1 goes by the `package.json` in each package's archive.

Nub reads the packages in its store, and asks the registry for an optional one that isn't there. So it doesn't download the variants for other systems. The lockfile stays as it is, and the next command that changes a dependency writes npm's version 3 with all that was missing. `nub remove` resolves for that, where it only takes the package out of a later lockfile. A package also gets an edge to each peer in range that it finds in the old tree, as it has one after reading a later lockfile. So what somebody removes stays while another package needs it as a peer.

Version 1 has one more gap. `requires` lists a package's optional dependencies among the others, and an entry only says that the package it holds is optional. So below a package that isn't optional, an optional entry is an optional dependency. Below an optional one the lockfile leaves it open, and only the package's own `package.json` says it: `esbuild` lists a binary for each system there.

Offline an install has the same result with the packages in the store. It leaves out an optional package that isn't there and names it in a warning.

- [[vendor/aube/crates/aube-lockfile/src/lib.rs#LockfileGraph#records_package_metadata]] tells which lockfiles lack the fields.
- [[vendor/aube/crates/aube/src/commands/install/resolve.rs#set_package_metadata]] takes them over from a package's manifest.
- [[vendor/aube/crates/aube/src/commands/install/resolve.rs#with_later_npm_fields]] completes a version 1 lockfile before a command writes it as version 3. The writer stops a debug build that forgets it.

## What npm's short metadata leaves out

npm's registry has a package's metadata in a full and in a short form. The short one is for installs. It has the `os` and `cpu` of each version, but no `libc`, and no `license` either.

That was so for all versions of eleven packages in December 2026: 274 had a `libc` in the full form and 6,221 a `license`, and none had either in the short one. So a binary for musl looks like one that runs on any Linux.

| Request | `os`, `cpu` | `libc`, `license` | Compressed |
| --- | --- | --- | --- |
| `/<name>` with `Accept: application/vnd.npm.install-v1+json` | Yes | No | 86 KB, the mean of 521 packages |
| `/<name>` | Yes | Yes | Up to many MB |
| `/<name>/<version>` | Yes | Yes | 1.3 KB, the mean of the same |

npm always reads the full form. pnpm 10 and 11 read it for optional dependencies, for the sake of `libc` ([pnpm/pnpm#9950](https://github.com/pnpm/pnpm/issues/9950)). A resolve in Nub needs the publish times for its checks of a release's age, which only the full form has.

Where Nub reads the short form for a lockfile, it asks for a version's own document as well when that can matter. A registry without such documents is asked for the full form. One that has too much to do (`429`, `502`, `503`, `504`) is asked again later, and then not at all, since a lockfile can do without the answer. The answer stays in the cache, so an offline install has it too.

- An install asks for an optional package for Linux whose `os` and `cpu` fit, before it downloads it.
- A conversion asks for every package for Linux, as the lockfile is for other machines too.
- npm's lockfile has the `license` of each package, so a conversion to it asks for all of them.

[[vendor/aube/crates/aube-registry/src/client/packument.rs#RegistryClient#fetch_packument_completed]] does it.

## How Nub answers

In a Bun or Yarn project Nub leaves out what the project's package manager does. In every other project it installs the package, as pnpm does, also where npm and Yarn 1 would refuse.

- [[vendor/aube/crates/aube-lockfile/src/io.rs#LockfileKind#required_elsewhere]] answers for each kind of lockfile. The match is exhaustive, so a new kind can't take pnpm's answer unnoticed.
- Yarn 4 with `nodeLinker: pnpm` has the lockfile of the other linker and another answer, so Nub reads that setting for this question. It has no say in the layout of `node_modules`.
- [[vendor/aube/crates/aube-resolver/src/platform.rs#filter_graph]] trims the finished graph by it. The lockfile is written before that, from the whole graph.
- An install, `rebuild`, `prune` and `check` all take their filter from [[vendor/aube/crates/aube/src/commands/install/settings.rs#optional_filter]]. `list` and `why` read the lockfile and show the package.
- The `bun.lock` writer gives `os`, `cpu` and `libc` to registry packages, and to optional ones from elsewhere, so that a frozen install doesn't download each platform's variant.

## Changelog

Revision history.

- 2026-12-25 — Added what Nub does without when a registry is too busy.
- 2026-12-25 — Added what npm's short metadata leaves out, and what Nub asks for instead.
- 2026-12-25 — Added lockfiles that don't say where a package runs, measured on npm 10.9, 11.21 and 12.2.
- 2026-12-23 — Added the mark on optional packages in pnpm's lockfile, measured on pnpm 10.34 and 12.30.
- 2026-12-23 — Initial publication.
