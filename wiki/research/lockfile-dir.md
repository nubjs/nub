# A lockfile in another folder

pnpm's `lockfileDir` keeps the lockfile outside the project. Every path in that file then starts at its own folder, and every command reads and writes only that file.

Measured on Linux on 2026-12-24 with pnpm 10.34.10, 11.29.1, and 12.30.1, on single projects and workspaces, with `lockfileDir` naming a folder inside the project and one beside it.

## What the file holds

The three releases agree. With `lockfileDir: ./locks` in the project `app`:

| Entry | Without the setting | In `app/locks` |
| --- | --- | --- |
| The project | `.` | `..` |
| A workspace's project | `packages/a` | `../packages/a` |
| `file:./dep` | `file:dep` | `file:../dep` |
| Its peer, in parentheses | `(dep@file:dep)` | `(dep@file:../dep)` |
| `resolution.directory` and a local archive | `dep`, `file:x.tgz` | `../dep`, `file:../x.tgz` |
| A patch, which only pnpm 10 records with its path | `patches/x.patch` | `../patches/x.patch` |
| `link:` of a project | `link:linked` | the same, as it starts at that project |
| `link:` of a local package | `link:dep/ln` | `link:../dep/ln` |

Specifiers stay as `package.json` has them. pnpm 10 writes the last row as `link:ln` with and without the setting.

`lockfileDir` also wins over `sharedWorkspaceLockfile: false`: there is one lockfile for the whole workspace.

A frozen install compares these paths, so a file that has them in another form is refused as outdated.

## Where a pnpmfile is

The default `.pnpmfile.cjs` is looked for beside the lockfile. The paths in `pnpmfile` and `globalPnpmfile` start there too in pnpm 10 and 11, and at the project in pnpm 12. Paths in `patchedDependencies` always start at the project.

pnpm 10 fails on a relative `lockfileDir` once a pnpmfile lies there. An absolute one works.

## What Nub does

Nub passes a lockfile around by the path it would have in the project, and every path in a graph starts at the project. Only two places know better:

- [[vendor/aube/crates/aube-lockfile/src/place.rs#on_disk]] says where the file is. Everything that reads or writes a lockfile goes through it.
- [[vendor/aube/crates/aube-lockfile/src/place.rs#Frame]] turns the paths around, once as pnpm's format is read and once as it is written.

The setting moves `pnpm-lock.yaml` and `nub.lock`. The lockfiles of npm, Yarn, and Bun stay in the project, since those have no such setting and look for the file there. In an npm or Bun project it isn't read at all, as [[pnpm-settings-files#pnpm's peer settings in npm and Bun projects]] says of another one.

If nothing is where the lockfile has a local package and `package.json` names another folder, the file counts as outdated, and the next install writes it again.

One lockfile belongs to one project or one workspace. If it has entries of another project, Nub stops before it writes, because a write would drop them.

## Changelog

Every revision to this document, with the date and what changed.

- 2026-12-24 — Initial publication.
