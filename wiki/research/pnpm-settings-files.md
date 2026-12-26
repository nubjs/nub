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

- The maps are `overrides`, `patchedDependencies`, `packageExtensions` and the like, listed in [[vendor/aube/crates/aube-util/src/engine_context.rs#PNPM_MANIFEST_SETTINGS]].
- pnpm 10.6 to 10.34 open the yaml late, so a few settings that they had already worked out don't count there at first: `sharedWorkspaceLockfile` before 10.8.0, `sideEffectsCache` and `sideEffectsCacheReadonly` before 10.8.1, `gitBranchLockfile` and the two `mergeGitBranchLockfiles` settings before 10.21.0, and `lockfile` before 11. The first release for each is in [[vendor/aube/crates/aube-util/src/engine_context.rs#pnpm_yaml_since]].
- A list in `.npmrc` takes a line for each entry, as `public-hoist-pattern[]=*eslint*`. pnpm reads `public-hoist-pattern=["a","b"]` as a single pattern.
- pnpm 11 and 12 ignore the machine's own directories in a project's yaml, and `otp` and `scope`, with a warning. The names are in [[crates/nub-cli/src/pm_engine/pnpm_settings.rs#MACHINE_SETTINGS]].
- pnpm before 10.5 refuses a `pnpm-workspace.yaml` that lists no project, with `packages field missing or empty`.
- pnpm 10.34, 11.29 and 12.30 fill in a `${VAR}` in a plain string setting of the yaml, and not in a list or a map. A proxy or registry setting written with one is dropped, with a warning from 11 on.
- pnpm 11 warns about a setting it doesn't know in the yaml and goes on. pnpm 12 does the same unless `packageManager` pins a release it satisfies, and then stops with `ERR_PNPM_UNRECOGNIZED_WORKSPACE_SETTINGS`. Measured on 11.29.1, 12.0.0 and 12.30.1.
- None of them reads a setting that no pnpm has, such as `default-trust` or `jail-builds`, and none warns about one in `.npmrc`. Nub reads these from `.npmrc` under every pnpm, by the mark that [[vendor/aube/crates/aube-settings/src/meta.rs#is_not_in_pnpm_npmrc_key]] reads.

## What Nub reads under a pinned pnpm

In a project that pins a pnpm before 11, Nub takes a setting from `pnpm-workspace.yaml` where that release does. The install, `nub ci`, `nub config`, and the switch below ask one table, [[vendor/aube/crates/aube-util/src/engine_context.rs#pnpm_yaml_since]].

- Two kinds of setting count in the yaml under every pnpm: what limits which packages may be installed and which of them may run scripts, such as `minimumReleaseAge` and `neverBuiltDependencies`, and a setting that no pnpm has. The first keeps a protection that the author wrote down, and pnpm has no say over the second. [[vendor/aube/crates/aube-manifest/src/workspace/config.rs#yaml_setting_counts]] decides.
- A pin that is a range counts as the newest release it takes, so `^9.0.0` reads as pnpm 9 and `>=9` as the latest.
- Without a pin every setting in the yaml counts, except where the `pnpm` field gives the same one.
- An install names a setting that it leaves out, with the file that the pinned release reads and the first release that takes it from the yaml. It says nothing if that file has the setting too.

Measured on pnpm 9.15.9, 10.0.0, 10.4.1, 10.5.0 to 10.5.2, 10.6.0, and 10.34.9 with one setting in the yaml, for `overrides`, `ignoredOptionalDependencies`, `packageExtensions`, `patchedDependencies`, `supportedArchitectures`, `autoInstallPeers`, `linkWorkspacePackages`, and `sharedWorkspaceLockfile`. The release for `sideEffectsCache` and the two `mergeGitBranchLockfiles` settings is read from pnpm's program and not run.

## pnpm's peer settings in npm and Bun projects

Nub reads pnpm's settings in every project, but not `autoInstallPeers` in one of npm or Bun. Those install the peers that are missing, and refuse a lockfile without them.

One line in a pnpm user's `~/.npmrc` would do that to each npm project on the machine. Measured with npm 11.21.3 and 12.2.3 and Bun 1.3.14 and 1.5.0, on the lockfile that Nub writes with each setting:

| Setting | The lockfile | A frozen install of npm or Bun |
| --- | --- | --- |
| `autoInstallPeers: false` | Lacks a peer that nobody has, a package's or the project's own | npm and Bun 1.3 refuse it, Bun 1.5 goes on without |
| `strictPeerDependencies: true` | The same as without. The install stops on a peer out of range | Takes it |
| `resolvePeersFromWorkspaceRoot: false` | A second version of a peer where the workspace root's is out of range | Takes it |
| `dedupePeerDependents: false` | The same as without | Takes it |

So the last three count in every project. The first is in [[vendor/aube/crates/aube-util/src/engine_context.rs#EngineContext]] as one of `pnpm_only_settings`, which the readers of `.npmrc` and of the environment leave out. An install names a line that it leaves out if it's in the project's own `.npmrc`. npm's setting for this is `legacy-peer-deps`, and Nub follows it.

[[lockfile-dir|`lockfileDir`]] is the other one that npm and Bun projects don't have, because both look for the lockfile in the project.

## Where `nub config set` writes

`nub config set` puts a setting where an install in the same folder reads it, and `nub config delete` takes it back out. Both ask what the install asks of each file: [[vendor/aube/crates/aube-registry/src/config/load.rs#npmrc_setting_counts]] and [[vendor/aube/crates/aube-manifest/src/workspace/config.rs#yaml_setting_counts]].

- A setting goes to `.npmrc` where it counts there, unless the workspace's yaml already gives it. The yaml outranks `.npmrc`, so the value is changed in the yaml.
- The rest go to `pnpm-workspace.yaml`, and only a project that declares pnpm gets a new one. A setting that no pnpm has never goes there, because a pinned pnpm 12 stops on it.
- With `--global`, a setting goes to the user's `.npmrc`, which is `~/.npmrc` unless `NPM_CONFIG_USERCONFIG` names another file. pnpm 11 and 12 keep the user's settings in a global `config.yaml`, which Nub reads in such a project and doesn't write. The command then says that the project doesn't read the value, and names what works.
- pnpm refuses some settings there because only a project can have them, `autoInstallPeers` for one. Asked of pnpm 11.29.1 and 12.30.1 for each setting that pnpm 12 has. The names are in [[crates/nub-cli/src/pm_engine/pnpm_settings.rs#PROJECT_ONLY]].
- Where no file will do, the command names an option of `nub install` or a variable. The settings table lists more options than Nub has, so the option comes from Nub's own parser. The variable is one that the settings are read from.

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

Without any of these, pnpm 9 builds every package, and pnpm 10 and later build none. An `onlyBuiltDependencies` with nothing on it stops all builds in each of them. So a switch to a pnpm before 10.26 writes that list even if none of the approvals in `allowBuilds` can go on it, for example because each names a version, and says which it left out. The denials go into `ignoredBuiltDependencies`. pnpm 9 doesn't know that field and ignores it, but Nub reads it in every pnpm project, and so does a switch to a later pnpm.

With `neverBuiltDependencies`, pnpm builds everything that isn't on that list, and takes names without a version there. pnpm 10 stops if `onlyBuiltDependencies` or `allowBuilds` is beside it. So where a project has the list, a switch to pnpm 9 or 10 adds the denials from `allowScripts` to it, and an approval takes a package off ([[crates/nub-cli/src/pm_engine/pnpm_settings.rs#SettingsMove#split_builds]]).

`nub approve-builds` and `nub add --allow-build` write a decision where the project's pnpm reads it, through [[vendor/aube/crates/aube-manifest/src/workspace/mutations.rs#set_allow_builds]]:

- For a pinned 10.0 to 10.25 the package goes to `onlyBuiltDependencies`: in `pnpm-workspace.yaml` from 10.5, and in the `pnpm` field of `package.json` before, or where the project already has the list there. Those releases skip the build of a package that only `allowBuilds` approves.
- Otherwise it goes to `allowBuilds` in `pnpm-workspace.yaml`, or to `pnpm.onlyBuiltDependencies` in `package.json` where a project on pnpm 10 or older has no such file.
- pnpm 9 builds everything until a project has the list, so a workspace on it gets `allowBuilds`, which Nub alone reads there.
- A denial is a `false` in `allowBuilds` under every pnpm. On 10.0 to 10.25 it also takes the package off the list, at every version, since that is all those releases go by.
- A new approval there drops an earlier `false`, which Nub would put before the list.

## Lists of names

How pnpm and Nub read the package names in each list that takes them.

Most lists go through one matcher in pnpm: `*` stands for any run of characters, `/` included, `?` for one character from pnpm 11 and for itself before, and everything else for itself. A list of `!name` entries alone takes every other name, and a mixed list is read in order. Hoist patterns, filters, `list`, `why`, `outdated`, `update`, `peerDependencyRules.ignoreMissing` and `allowAny`, and `ignoredOptionalDependencies` use it, in pnpm and in Nub, through [[vendor/aube/crates/aube-util/src/name_match.rs#NameMatcher]].

Build approvals take a name as written. `allowBuilds: { "esb*": true }` approves no package in pnpm 10.34, 11.29 and 12.30, and neither does `esb*` in the `allowScripts` of npm 12.2 or the `trustedDependencies` of Bun 1.5. npm 12 reads `esbuild@*` as `esbuild`, and a `false` for either wins over a `true` for the other ([[vendor/aube/crates/aube-manifest/src/lib.rs#add_build_answer]]). An entry that denies keeps its `*` in Nub, in every field, so `"@babel/*": false` still skips a scope when every other build is allowed.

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
- 2026-12-24 — Added the settings that pnpm 10 took from the yaml later than 10.6, and what Nub reads there under a pinned release.
- 2026-12-24 — Added where `nub config set` writes, and which settings pnpm refuses in its global file.
- 2026-12-24 — Added where an approved or denied build is written for each pnpm.
- 2026-12-24 — Added which of pnpm's peer settings count in npm and Bun projects.
- 2026-12-24 — Added what `nub config set` names where no file sets a value.
- 2026-12-24 — Added `lockfileDir` as a setting that npm and Bun projects don't have.
- 2026-12-25 — Added what goes beside `neverBuiltDependencies`, measured on pnpm 9.15, 10.20, and 10.34.
- 2026-12-25 — Added which file `--global` writes when `NPM_CONFIG_USERCONFIG` names one.
