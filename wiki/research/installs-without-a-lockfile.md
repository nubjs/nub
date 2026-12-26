# Installs without a lockfile

What a package manager goes by when a project turns its lockfile off, and how Nub follows it. npm and pnpm keep a second lockfile inside `node_modules`, so versions stay as they are until something updates them.

Measured on Linux on 2026-12-24 with npm 11.21.3 and 12.2.3 and pnpm 9.15.9, 10.34.10, and 11.29.1, against a local registry that publishes a newer version of two packages after the first install.

## What stays and what moves

Both package managers leave the project's own lockfile alone, whatever state it is in: it isn't read, changed, or deleted. They differ in where the setting stops.

| With the lockfile off | npm 11, 12 | pnpm 9, 10 |
| --- | --- | --- |
| `install`, `add`, `remove`, `dedupe` | the installed versions stay | the same |
| `update` | the newest in range | the same |
| `node_modules` is gone | the newest in range | the same |
| The first install after the setting | the newest in range | the installed versions stay |
| An old lockfile lies there | the newest in range on every install | the installed versions stay |
| A frozen install | goes by the project's lockfile | refused |
| `--package-lock-only`, `--lockfile-only` | writes the project's lockfile | refused |
| The setting is taken out again | the installed versions are written to a lockfile | the same |

npm records what it installed in `node_modules/.package-lock.json`, and pnpm in `node_modules/.pnpm/lock.yaml`. npm starts from its record only when the project has no lockfile on disk, which is why a leftover file makes it resolve everything again.

## Which line turns it off

npm's name for the setting is `package-lock`, and pnpm's is `lockfile`. pnpm 9 and 10 also read npm's, as the same setting.

| Read from | npm 11, 12 | pnpm 9, 10 | pnpm 11 |
| --- | --- | --- | --- |
| `package-lock` in `.npmrc` | yes | yes | no |
| `npm_config_package_lock` | yes | yes | no |
| `lockfile` in `.npmrc` | no | yes, and it wins over `package-lock` | no |
| `lockfile` in `pnpm-workspace.yaml` | no | no | yes |
| `packageLock` in `pnpm-workspace.yaml` | no | no | yes |

For npm the environment wins over the project's file, that over the user's, and that over the global one. `false`, `null`, and `undefined` turn the lockfile off. Any other text leaves it on, `0` and `no` included, while pnpm takes those two as off.

npm 11 has a second name for it, `shrinkwrap`. npm 12 dropped that name along with `npm-shrinkwrap.json`.

## What Nub does

Nub keeps the lockfile it would have written in `node_modules/.store/.nub-lockfile`, in the project's own format. Every command that reads or writes a lockfile goes there instead, so none of them needs a rule of its own.

[[vendor/aube/crates/aube-lockfile/src/place.rs#on_disk]] is the one place that knows, for this and for [[lockfile-dir]]. Everything else passes the path that the lockfile has in the project, which its entries are relative to.

- `lockfile=false` turns it off in every project. `package-lock=false` does where the project's own package manager reads it: in npm projects, and in pnpm projects that declare pnpm 10 or older ([[crates/nub-cli/src/pm_engine/mod.rs#package_lock_is_off]]).
- A pnpm project that declares no version and commits a `pnpm-lock.yaml` keeps using it. The file shows that its pnpm doesn't follow the line.
- In npm projects `nub ci`, `--frozen-lockfile`, and `--lockfile-only` go by the project's lockfile. In all others they are refused, as in pnpm.
- The first install after the setting moves the versions once, as npm's does. From then on they stay, also beside a leftover lockfile.
- When the setting is taken out, the kept file becomes the project's lockfile, unless the project has one.

A kept lockfile that can't be read counts as none, since nobody edits it. Install state doesn't hold it, because `--force` drops the state and the versions stay.

## Changelog

Every revision to this document, with the date and what changed.

- 2026-12-24 — Initial publication.
