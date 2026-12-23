# A package.json that starts with a byte order mark

Windows PowerShell 5.1 and some Windows editors start a UTF-8 file with a byte order mark. Every package manager reads past it in a `package.json`, and Nub does too.

Measured on Linux with npm 10.9.11 and 11.21.3, pnpm 10.34.10, 11.29.1 and 12.30.1, Yarn 1.22.22 and 4.19.0, and Bun 1.5.0.

## What the tools do

All eight read the file as if the mark weren't there, and drop it when they write the file.

| Case | Result, the same for all eight |
| --- | --- |
| `install`, with the mark in the project's file | Installs as without the mark, with the same lockfile |
| `add`, `remove` | Edits the file and writes it without the mark |
| The mark in a workspace member, a `file:` directory, or a tarball | Reads its dependencies and links its commands |

- `install` leaves the file as it is, except in Yarn 4, which wrote it anew and dropped the mark.
- npm's `pkg set` and `version`, and pnpm's `version`, drop the mark as well.
- Node reads past it too, and finds a package's `main`.

`JSON.parse` and `serde_json` both refuse the mark, so a tool has to drop it before it parses.

## How Nub reads the file

[[crates/nub-package-json/src/lib.rs]] is the only reader. `nub-core` and the engine's `aube-util` export it as `package_json`, and the native addon and the phantom scanner use it directly.

A reader that parses the text itself mostly takes the failure for an absent field, so the file seems to declare no package manager, no workspaces and no dependencies. That is silent, which is why `scripts/package-json-readers.test.mts` fails on a read or a parse of the file that goes past the crate, and lists the few that may, each with its reason.

A file that is no JSON is different. The install stops with the parser's message before it chooses a lockfile.

## Changelog

Revision history.

- 2026-12-23 — Initial publication.
