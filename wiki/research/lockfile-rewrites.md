# What a new dependency changes in a lockfile

Adding one small package should change a few lines of the lockfile. npm and Bun decide very differently which of the other lines stay. This records their rules, and how Nub follows them.

Measured by adding one package to the committed lockfiles of public projects, with the project's package manager and with Nub, and on made-up projects for each rule by itself. The versions are npm 11.21 and 12.2, Bun 1.3.14 and 1.5.0, Yarn 1.22 and 4.19, and pnpm 9.15, 10.34, 11.29, and 12.30. The reasons are read from each one's source.

## npm

npm starts from the tree that `package-lock.json` describes and changes only what a new edge forces. Everything that is still in range stays at its place, with the text it had.

- **The version of the format stays.** A version 2 file keeps the nested `dependencies` section that npm 6 reads, which npm derives from the tree at every write (`#buildLegacyLockfile`). Version 1 becomes 3, which is what a new file gets. npm 12 writes version 4 for a patched package or `packageExtensions`.
- **Each copy has facts of its own.** `resolved`, `integrity`, `license`, `engines`, `funding`, and `deprecated` are recorded for each folder in `node_modules`. Two copies of one version can differ in them, because npm wrote them at different times.
- **A copy keeps what it finds.** An edge holds for any version in range, so two copies of the same version can lead to different versions of a dependency, each to the one that is nearest. npm unifies them only when it places one of them anew.
- **An override moves only what it rules out.** `{ "lib": "^1.0.0" }` leaves two copies of `lib` at 1.0.0 and 1.1.0, and `{ "lib@1.2.0": "1.1.0" }` leaves any version but 1.2.0. The lockfile doesn't record overrides, so npm compares each edge with the version that is there (`Edge.satisfiedBy`).
- **A git package goes by its commit.** npm leaves the checksum out of some entries and never compares it, because it depends on how the archive was made.
- **A peer that npm once installed stays**, also where nothing else depends on it any more. An optional peer that nothing provides is no problem, and npm doesn't install one for it.
- **What a tarball ships** is listed with `inBundle` once npm has unpacked the package. An install unpacks what this platform needs, so a package for another platform stays without a list. Under `--package-lock-only` npm opens a locked package only if something it ships is missing from the tree or out of range there, whatever the platform, and never one that only a workspace package uses.
- **The flags** `dev`, `optional`, `devOptional`, and `peer` are computed over the whole tree, and an edge to an optional peer counts. npm drops what nothing needs after that and doesn't compute them again, so a flag can change one write later.

## Bun

Bun builds the whole tree again at every write. Its `bun.lock` stays the same because the walk is deterministic, and changes where the walk meets another version first.

- The walk goes breadth first from the workspace's projects. Inside a package the sections come in the order `devDependencies`, `optionalDependencies`, `dependencies`, and peers, and each is sorted by name.
- A dependency goes into the topmost folder without another version of that name. If a folder on the way up has another one, it goes right below its dependent. A `file:` folder never moves up.
- A peer is met by any copy in range, and by whatever the workspace root depends on, in range or not.
- A copy that became redundant is dropped, and one that can move up moves. A frozen install takes the file either way.
- The entry of a package that hasn't changed keeps its text.

## A dependency on a tag

A range tells whether the locked version still fits, and a tag like `latest` doesn't. So each package manager has its own rule for when a tag is looked up again.

The tag moves to a newer version after the project is locked, and then one command runs:

| | npm, Bun, Yarn | pnpm 9 and 10 | pnpm 11 | pnpm 12 |
| --- | --- | --- | --- | --- |
| The project's own tag, `add` of something else | stays | stays | moves | |
| The project's own tag, `install` with a new dependency | stays | stays | moves | moves |
| The project's own tag, `remove` of something else | stays | stays | stays | stays |
| A tag in another project of the workspace, `add` | stays | moves | moves | |
| A tag in another project of the workspace, `install` | stays | stays | moves | moves |
| A tag that an override gives a package, `add` | stays | moves | moves | |
| A tag that an override gives a package, `install` | stays | moves | moves | stays |
| Any tag, `update` | moves | moves | moves | moves |

npm takes any version from a registry for a tag (`depValid` in Arborist), Bun and Yarn compare the text in `package.json` with the one that is locked, and pnpm 11 looks it up in every resolve.

If the locked tag is gone from the registry, npm, Bun, Yarn, and pnpm up to 10 go on with the locked version, and pnpm 11 and 12 stop. `update` stops in all of them but Yarn 4.

So a tag in an override that is added to a locked project changes nothing in npm. `bun.lock` records the overrides, and Bun looks a new one up.

`*` has the same question where it is locked at a prerelease. No range admits a prerelease by itself, but npm, pnpm, and Bun 1.5 give `*` whatever `latest` names, and Yarn 4 takes the newest prerelease of a package without releases. For a project's own `*`, pnpm 11 and 12 take a release where there is one. npm, Bun, and Yarn leave a locked prerelease alone, for a peer too. pnpm looks the version up again with the next `add` or `install`.

## When a project moves the peer of a library

A library has `react@^18.0.0` as its peer, and the project goes from 18 to 19. The library's range doesn't fit any more, and the question is which version it loads.

| | The project depends on the library | Only a package of the project does |
| --- | --- | --- |
| npm 11 and 12 | The project's new version | Its own copy of the old one, beside a copy of the library |
| Bun 1.3 and 1.5 | The new version | The new version |
| pnpm 11 and 12 | The new version | The new version |

npm keeps the second in range and not the first. `npm ci` then refuses npm's own lockfile with `ERESOLVE`, unless it runs with `--force`.

Where the project that moves is a member of the workspace and the root stays on the old version, npm leaves the library at the top with the root's, and the member's copy of the peer isn't seen by it.

## How Nub keeps it

A resolve gives a graph with one record per version, and a lockfile of npm or Bun has more than that. So Nub reads the rest beside the graph and starts each write from it.

- **npm's file:** [[vendor/aube/crates/aube-lockfile/src/npm/existing.rs#Existing]] is the lockfile that a write replaces. It gives the version of the format, the place of each package, and the entry of each copy. An entry is kept as it stands if the new one says nothing else, where another checksum of the same commit counts as nothing, and [[vendor/aube/crates/aube-lockfile/src/npm/legacy.rs#dependencies]] derives the older section.
- **npm's copies:** [[vendor/aube/crates/aube-lockfile/src/npm/copies.rs#NpmCopy]] is a copy that finds another version than its record says. [[vendor/aube/crates/aube-lockfile/src/npm/copies.rs#LockfileGraph#keep_tree]] takes them over after a resolve, with the versions that only they lead to, unless an update or an override moves one.
- **Room in npm's tree:** packages stay where the file has them, so one can stand where it doesn't see the new version of its peer. `npm update` starts without the old tree and has no such problem. So [[vendor/aube/crates/aube-lockfile/src/npm/write.rs#place_tree]] also builds the tree from nothing if a required peer refuses what it finds, or if a dependency has no room. If fewer do there, the packages concerned and what they find are placed again, or all of them where that isn't enough. A peer that the resolve leaves alone doesn't count: if the root moves React, the library of a workspace project goes with it, as with npm.
- **npm's overrides:** [[vendor/aube/crates/aube-resolver/src/asked.rs#Places]] walks npm's tree and says for each copy whether an override leaves the version that it finds. A resolve and the check of a lockfile both ask it, so what one leaves, the other takes.
- **What tarballs ship:** [[vendor/aube/crates/aube/src/commands/install/bundles.rs#without_their_bundles]] is npm's rule for the packages that it leaves without a list.
- **Bun's file:** [[vendor/aube/crates/aube-lockfile/src/bun/place.rs#place]] keeps each package at the place that `bun.lock` records and uses Bun's walk for what is new. A place is given up when nothing finds the package there, or when the copy above it is gone or became the same package. Bun would drop a redundant copy at that point; Nub leaves it, and Bun takes both.
- **Tags:** [[vendor/aube/crates/aube-lockfile/src/io.rs#LockfileKind#keeps_locked_tags]] says which lockfiles hold one. pnpm 11 and 12 look it up again, and so does a pnpm project that declares no version. What an override gave a package by a tag stays in all of them. A project's `*` stays at a prerelease in every project but pnpm's.

Which copy a package links follows from the same text: an install links the lockfile that it writes, read back ([[research/pnpm-peer-copies#How many copies of a package pnpm installs#Projects npm, Bun and Yarn manage]]).

Bun's walk isn't copied for the whole file, because what a peer may share has changed between its releases, and a copy that moves to the top gives every dependent of the old one an entry of its own.

## Changelog

Revision history.

- 2026-12-24 — Initial publication.
- 2026-12-25 — Added what happens in npm's tree if there is no room for a new version of a peer.
