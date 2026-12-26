# What a new dependency changes in a lockfile

Adding one small package should change a few lines of the lockfile. This records what the package managers leave alone, and how Nub follows them.

Measured by adding one package to the committed lockfiles of public projects, with the project's package manager and with Nub, and on made-up projects for each rule by itself. The versions are npm 11.21 and 12.2, Bun 1.3.14 and 1.5.0, Yarn 1.22 and 4.19, and pnpm 9.15, 10.34, 11.29, and 12.30. The reasons are read from each one's source.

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

## How Nub keeps it

Nub goes by the package manager whose lockfile the project has.

- **Tags:** [[vendor/aube/crates/aube-lockfile/src/io.rs#LockfileKind#keeps_locked_tags]] says which lockfiles hold one. pnpm 11 and 12 look it up again, and so does a pnpm project that declares no version. What an override gave a package by a tag stays in all of them. A project's `*` stays at a prerelease in every project but pnpm's.

## Changelog

Revision history.

- 2026-12-24 — Initial publication.
