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

## Workspaces that a project lists

Yarn 4 also reads `workspaces` in the `package.json` of each project it finds, and takes what that lists into the same workspace, to any depth.

```
package.json                      # the workspace: lists packages/*
packages/a/package.json           # lists inner/*
packages/a/inner/x/package.json   # is-even 1.0.0
packages/b/package.json           # depends on is-even 1.0.0
```

Yarn 4 links `packages/b` to `packages/a/inner/x`. npm, Bun, Yarn 1, and pnpm read the field in the root alone, so there the workspace has two projects and `is-even` comes from the registry. pnpm doesn't read a `pnpm-workspace.yaml` in `packages/a` for this either.

A `yarn.lock` in `packages/a`, even an empty one, makes that folder a project of its own when Yarn 4 runs there. A run from the root still includes it. Measured with Yarn 4.9.2, npm 12.2.0, Bun 1.5.0, Yarn 1.22.22, and pnpm 9.15.9, 11.29.1, and 12.30.1.

A `yarn.lock` still names a workspace after its folder is deleted or taken off the list. `yarn install --immutable` then fails, since what depended on it has to be resolved again.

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

## Projects that ignore their workspace

pnpm's `--ignore-workspace` makes the project it runs in, the root included, one that the workspace doesn't list.

Measured on 2026-12-25 with pnpm 10.34.10, 11.29.1, and 12.30.1, which agree unless a line says otherwise.

- The lockfile and `node_modules` go into the project's folder. Its siblings and the root stay as they are.
- No `pnpm-workspace.yaml` is read, not even one in the project itself. Overrides, catalogs, and build approvals in it don't count.
- A `workspace:` dependency can't be resolved.
- `run -r` runs the script in that project alone.
- `run` and `exec` find the project's own programs, and none that only the root has.
- At the root, a frozen install leaves the lockfile as it is. Where one resolves, pnpm 10, 11, and 12.0 keep the other projects in the lockfile, and 12.30.1 takes them out. The next install of the workspace adds them again.
- It's an option of the command line. As a setting, `ignoreWorkspace` does nothing.

## What Nub does

Nub installs the project that the declared package manager would, by its release where that matters.

- From `tools/x/src`, Nub installs `tools/x` for pnpm 11.27.1 and later too. That is the `node_modules` the code there loads from.
- The workspace's registries, credentials, release age, trust policy, script settings, and build approvals still apply to an unlisted project. Leaving the member list doesn't lift them, and a private name never goes to the public registry because of it. `linkWorkspacePackages` in the workspace's `bunfig.toml` doesn't apply, because it only says how the workspace's projects depend on each other.
- A `pnpm-workspace.yaml` in the project doesn't lift them either, unless it lists projects of its own. pnpm saves build approvals and catalogs in that file. What it sets ranks above the workspace's settings.
- With `--ignore-workspace`, any project is one that the workspace doesn't list. So the workspace's safeguards still apply, as do those in the project's own `pnpm-workspace.yaml`, but no other setting in these files.
- A Yarn 4 project is refused, as Yarn does.
- In a Yarn 4 project, an install covers the projects that a project lists. It starts from the outermost workspace, or from the nearest one with a `yarn.lock`. `nub pm use` refuses a switch to a package manager that would leave them out.
- An entry in a Yarn 4 lockfile for a workspace that nothing lists counts for nothing, so a frozen install refuses the lockfile if something depends on it.
- Only package-manager commands follow this rule. A script run in an unlisted project still gets the workspace's commands, `nub.jsonc`, and Node version. With a `pnpm-workspace.yaml` in the project, or with `--ignore-workspace`, it finds only the project's own commands.

The rule is `WorkspaceRule` in `vendor/aube/crates/aube-manifest/src/workspace.rs`, and `packages_matching_in_turn` in `vendor/aube/crates/aube-workspace/src/lib.rs` finds what the projects list. The settings an unlisted project keeps are listed in `vendor/aube/crates/aube-settings/src/inherit.rs`.

## Changelog

Every revision to this document, with the date and what changed.

- 2026-12-22 — Initial publication.
- 2026-12-23 — Added what a `pnpm-workspace.yaml` in the unlisted project does to the workspace's settings.
- 2026-12-24 — Added the workspaces that a project lists itself.
- 2026-12-25 — Added projects that ignore their workspace.
