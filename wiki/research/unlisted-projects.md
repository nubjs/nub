# Projects a workspace doesn't list

Which project an install acts on when the nearest `package.json` sits below a workspace whose patterns don't match it, and which of the workspace's settings reach it there.

Measured on Linux on 2026-12-22 with npm 11.21.3 and 10.9.11, Yarn 1.22.22 and 4.12.0, Bun 1.5.0, and pnpm 10.34.4 through 12.30.1, against a local registry. [[workspace-discovery-walk-up]] covers the search for the workspace itself.

## Which folder gets the lockfile

Most package managers install such a project by itself. Yarn 4 refuses to install it, and pnpm installed the whole workspace until 11.27.1 and 12.6.0.

```
package.json            # the workspace: lists packages/*
packages/a/package.json
packages/a/demo/package.json
tools/x/package.json
tools/x/src/
docs/
```

The table shows where `<pm> install` writes the lockfile, by the folder it runs in.

| Run in | npm | Bun | Yarn 1 | Yarn 4 | pnpm 11.27.1+ | pnpm 12.6.0+ | older pnpm |
|---|---|---|---|---|---|---|---|
| `tools/x`, unlisted | `tools/x` | `tools/x` | `tools/x` | refuses | `tools/x` | `tools/x` | workspace |
| `packages/a/demo`, inside a member | itself | itself | itself | refuses | itself | itself | workspace |
| `node_modules/dep` | itself | itself | itself | refuses | itself | itself | workspace |
| `tools/x/src`, no `package.json` | `tools/x` | `tools/x` | `tools/x` | refuses | workspace | `tools/x` | workspace |
| `docs`, no project above it but the root | workspace | workspace | workspace | workspace | workspace | workspace | workspace |

A `pnpm-workspace.yaml` without `packages` lists no project, so from the same two releases on it covers the root project alone.

## Nested workspaces

A workspace inside another one ends the search for every package manager but npm and Yarn 4, which go on to an outer workspace that lists the project.

The project is `group/m/app`. The workspace in `group/m` doesn't list it.

| The outer workspace | npm | Bun | Yarn 1 | Yarn 4 | pnpm 11.27.1+, 12.6.0+ | older pnpm |
|---|---|---|---|---|---|---|
| lists `group/m/app` | outer workspace | `group/m/app` | `group/m/app` | outer workspace | `group/m/app` | `group/m` |
| doesn't list it | `group/m/app` | `group/m/app` | `group/m/app` | refuses | `group/m/app` | `group/m` |

## Which settings reach it

A project that installs by itself mostly loses the workspace's settings with it: the registry, its token, the release age, and the build approvals.

| Package manager | Workspace file | Applied in the unlisted project |
|---|---|---|
| npm 10, 11 | `.npmrc` | nothing |
| Bun 1.5 | `.npmrc`, `bunfig.toml` | nothing |
| pnpm 11.28.7+, 12.15.0+ | `.npmrc`, `pnpm-workspace.yaml` | nothing |
| Yarn 1 | `.npmrc`, `.yarnrc` | the scope's registry and token, `ignore-scripts` |
| Yarn 4, where the project has its own `yarn.lock` | `.yarnrc.yml` | everything |

With nothing applied, the project's private dependencies are looked up on the user's default registry.

## What Nub does

Nub installs the project that the declared package manager would, by its release where that matters.

- From `tools/x/src`, Nub installs `tools/x` for pnpm 11.27.1 and later too. That is the `node_modules` the code there loads from.
- The workspace's registries, credentials, release age, trust policy, script settings, and build approvals still apply to an unlisted project. Leaving the member list doesn't lift them, and a private name never goes to the public registry because of it.
- A `pnpm-workspace.yaml` in the project doesn't lift them either, unless it lists projects of its own. pnpm saves build approvals and catalogs in that file. What it sets ranks above the workspace's settings.
- A Yarn 4 project is refused, as Yarn does.
- Only package-manager commands follow this rule. A script run in an unlisted project still gets the workspace's commands, `nub.jsonc`, and Node version. With a `pnpm-workspace.yaml` in the project, it finds only the project's own commands.

The rule is `WorkspaceRule` in `vendor/aube/crates/aube-manifest/src/workspace.rs`. The settings an unlisted project keeps are listed in `vendor/aube/crates/aube-settings/src/inherit.rs`.

## Changelog

Every revision to this document, with the date and what changed.

- 2026-12-22 — Initial publication.
- 2026-12-23 — Added what a `pnpm-workspace.yaml` in the unlisted project does to the workspace's settings.
