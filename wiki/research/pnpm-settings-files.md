# Where each pnpm reads a project's settings

Which file each pnpm release reads a project's settings from, and where Nub puts them when a project switches to pnpm.

## Three files

Each release reads a setting from one file, or from two where one wins:

| pnpm | `.npmrc` | `pnpm-workspace.yaml` | `pnpm` in `package.json` |
| --- | --- | --- | --- |
| 9 to 10.4 | every setting but the maps | `packages` and the catalogs | the maps and the build lists |
| 10.5 | the same | also the maps and the build lists, `overrides` from 10.5.1 | the same, over the yaml |
| 10.6 to 10.34 | the same | every setting, over `.npmrc` | the same, over the yaml |
| 11 and 12 | registries, credentials, proxies and certificates | every setting | nothing, with a warning |

Measured on pnpm 9.15.9, 10.4.1, 10.34.9, 11.29.1 and 12.30.1 with each setting alone in each file, read by pnpm's own config reader for 9 to 11 and by `pnpm config list --json` for 12. Also:

- The maps are `overrides`, `patchedDependencies`, `packageExtensions` and the like, listed in [[crates/nub-cli/src/pm_engine/pnpm_settings.rs#MANIFEST_SETTINGS]].
- A list in `.npmrc` takes a line for each entry, as `public-hoist-pattern[]=*eslint*`. pnpm reads `public-hoist-pattern=["a","b"]` as a single pattern.
- pnpm 11 and 12 ignore the machine's own directories in a project's yaml, and `otp` and `scope`, with a warning. The names are in [[crates/nub-cli/src/pm_engine/pnpm_settings.rs#MACHINE_SETTINGS]].
- pnpm before 10.5 refuses a `pnpm-workspace.yaml` that lists no project, with `packages field missing or empty`.
- pnpm 10.34, 11.29 and 12.30 fill in a `${VAR}` in a plain string setting of the yaml, and not in a list or a map. A proxy or registry setting written with one is dropped, with a warning from 11 on.
- pnpm 11 warns about a setting it doesn't know in the yaml and goes on. pnpm 12 does the same unless `packageManager` pins a release it satisfies, and then stops with `ERR_PNPM_UNRECOGNIZED_WORKSPACE_SETTINGS`. Measured on 11.29.1, 12.0.0 and 12.30.1.
- None of them reads a setting that no pnpm has, such as `default-trust` or `jail-builds`, and none warns about one in `.npmrc`. Nub reads these from `.npmrc` under every pnpm, by the mark that [[vendor/aube/crates/aube-settings/src/meta.rs#is_not_in_pnpm_npmrc_key]] reads.

## Settings that came later

Many settings are younger than pnpm 9, and an older release reads them from no file. Among them are `minimumReleaseAge` (10.16), `trustPolicy` (10.21) and `blockExoticSubdeps` (10.26).

The release of each, from the program of every release from 9.0.0 to 11.29.1, is in [[crates/nub-cli/src/pm_engine/pnpm_settings.rs#SINCE]], and the release that dropped one in [[crates/nub-cli/src/pm_engine/pnpm_settings.rs#UNTIL]].

## Approving builds

The settings that approve a package's build scripts changed shape:

| pnpm | Approved | Denied |
| --- | --- | --- |
| 9, 10.0 | `onlyBuiltDependencies` | `neverBuiltDependencies`, not beside the other |
| 10.1 to 10.25 | `onlyBuiltDependencies` | `ignoredBuiltDependencies` |
| 10.26 to 10.34 | `allowBuilds` or the lists | `allowBuilds` or the lists |
| 11 and 12 | `allowBuilds` | `allowBuilds` |

A version in a package's name, as `esbuild@0.25.0`, counts from 10.19.

## Lists of names

How pnpm and Nub read the package names in each list that takes them.

Most lists go through one matcher in pnpm: `*` stands for any run of characters, `/` included, `?` for one character from pnpm 11 and for itself before, and everything else for itself. A list of `!name` entries alone takes every other name, and a mixed list is read in order. Hoist patterns, filters, `list`, `why`, `outdated`, `update`, `peerDependencyRules.ignoreMissing` and `allowAny`, and `ignoredOptionalDependencies` use it, in pnpm and in Nub, through [[vendor/aube/crates/aube-util/src/name_match.rs#NameMatcher]].

Build approvals take a name as written. `allowBuilds: { "esb*": true }` approves no package in pnpm 10.34, 11.29 and 12.30, and neither does `esb*` in the `allowScripts` of npm 12.2 or the `trustedDependencies` of Bun 1.5. npm 12 reads `esbuild@*` as `esbuild`. An entry that denies keeps its `*` in Nub, in every field, so `"@babel/*": false` still skips a scope when every other build is allowed.

`minimumReleaseAgeExclude` and `trustPolicyExclude` share code of their own in pnpm, which matches each entry by itself and takes exact versions only. Nub reads the first another way, measured with pnpm 10.34, 11.29 and 12.30:

- `!ms` alone exempts every package but `ms` in pnpm, and none in Nub.
- `m?` exempts `ms` in pnpm 11 and 12, and none in Nub.
- `ms@^2.0.0` stops pnpm's install with `ERR_PNPM_INVALID_MINIMUM_RELEASE_AGE_EXCLUDE`, and exempts `ms` 2.x in Nub.

`updateConfig.ignoreDependencies` keeps a package at its version in `update`, also measured with those releases:

- pnpm 10.34 keeps nothing for the list in `pnpm-workspace.yaml`, and Nub keeps what the list names.
- `[m]s` keeps nothing in pnpm 11 and 12, and keeps `ms` in Nub.
- `!ms` alone keeps nothing in pnpm 11 and Nub, and every package but `ms` in pnpm 12.
- `*` with `!ms` keeps every package in pnpm 11 and Nub, and every package but `ms` in pnpm 12.

## The default catalog

`catalog` and `catalogs.default` name one catalog. Every pnpm from 9 to 12 refuses a file that has both, with `The 'default' catalog was defined multiple times`. Nub reads both, and for a package in each it takes `catalogs.default`.

## Switching to pnpm

`nub pm use pnpm` reads the project's settings by the rules of the package manager it had, then puts each where the pinned release reads it. [[crates/nub-cli/src/pm_engine/pnpm_settings.rs#SettingsMove]] does it:

- For pnpm 11 and later, the settings in `.npmrc` and in the `pnpm` field go to `pnpm-workspace.yaml`. Registries and credentials stay in `.npmrc`.
- A setting that no pnpm has goes to `.npmrc`, out of the yaml, where pnpm 12 stops on it. `jailBuildPermissions` is a map and has no form in `.npmrc`, so it stays in the yaml, and for pnpm 12 the summary says that pnpm refuses it.
- A value with a login in an address, or with a `${VAR}` that pnpm would leave as it is where it goes, stays in `.npmrc`, which a project often keeps out of the repository.
- For pnpm 10, a map goes to the yaml from 10.5, and to the `pnpm` field before. A list on one line becomes a line for each entry.
- `allowBuilds` becomes the two lists for a release before 10.26, and the lists become `allowBuilds` for 11 and later.
- A setting that was in both files keeps the value that counted.
- The settings that arrange `node_modules` are copied to the yaml and also stay in `.npmrc`, where Nub reads them under every pnpm.
- A setting that the new release reads from no file stays where it is, and the summary names it. A switch to npm, Yarn or Bun names the settings in `.npmrc` that it doesn't read.

The default catalog keeps the name that the yaml already has for it, and `catalog` where it has neither.

`nub pm use nub` from pnpm 10.6 or later takes the yaml's value of a setting that is in both files, except for the layout, which Nub took from `.npmrc`.

## Changelog

Revision history.

- 2026-12-23 — Initial publication.
- 2026-12-23 — Added how each list of package names is read.
- 2026-12-23 — Added how pnpm treats a setting it doesn't know, and where Nub reads and puts settings that no pnpm has.
