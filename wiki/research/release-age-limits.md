# Release age limits where a registry has no publish times

A limit such as `minimumReleaseAge` compares publish times, and some registries leave those out for some or all versions. This records which version each package manager installs then, what `pnpm import` does under a limit, and how Nub follows them.

Measured on pnpm 10.34, 11.29 and 12.30, npm 11.20 and 12.2, Bun 1.4 and Yarn 4.19 with local registries, and read in `pnpm11/resolving/npm-resolver/src` at `github.com/pnpm/pnpm`.

## What each tool installs

pnpm 10 and Yarn take no version of unknown age. npm and Bun take it without a word. pnpm 11 and 12 judge the package as a whole.

`tool` has 1.0.0 and 1.1.0 from long ago and 1.2.0 from an hour ago. A project asks for `^1.0.0` with a limit of one day.

| Versions without a time | pnpm 10 | pnpm 11 and 12 | npm and Bun | Yarn 4 |
| --- | --- | --- | --- | --- |
| none | 1.1.0 | 1.1.0 | 1.1.0 | 1.1.0 |
| all | error | 1.2.0 | 1.2.0 | error |
| 1.2.0 | 1.1.0 | 1.2.0 | 1.2.0 | 1.1.0 |
| 1.0.0 | 1.1.0 | 1.2.0 | 1.1.0 | 1.1.0 |

pnpm 11 and 12 drop a `time` map that leaves out a single version of the package, so every version passes then, a young one with a known date too. The comment on `dropIncompletePublishTimes` gives the reason: npmmirror dates only what it synced after it began to record times. pnpm 11 warns once for such a package.

With `minimumReleaseAgeIgnoreMissingTime: false` the two refuse the package instead. The setting is on by default, and `trustPolicy: no-downgrade` follows it as well.

The date of a package's last change settles the question where it is older than the limit, because it bounds every version. pnpm 11 and 12 read it from `modified`; pnpm 10 doesn't.

## What Nub does

The tool that a limit belongs to decides. Nub's own limit takes no version of unknown age.

| Limit | A version without a time |
| --- | --- |
| any, in a pnpm 11 or 12 project | passes with the whole package |
| `min-release-age` or `before`, in an npm project | passes |
| `minimumReleaseAge` in `bunfig.toml` | passes |
| `minimumReleaseAge` in a pnpm 10 project | is refused |
| `npmMinimalAgeGate`, in a Yarn project | is refused |
| Nub's own 24 hours, or `minimumReleaseAge` in a project of another tool | is refused |

Nub warns with `WARN_NUB_RELEASE_AGE_MISSING_TIME` and names the versions that passed. `minimumReleaseAgeIgnoreMissingTime: false` and `paranoid` refuse them in every project, and `minimumReleaseAgeStrict: false` lets them pass where the table refuses them.

[[vendor/aube/crates/aube-resolver/src/types.rs#UndatedVersions]] has the three rules, and [[vendor/aube/crates/aube/src/commands/release_age.rs]] picks one for a project. The check for a downgrade of trust gets the same rule, since it orders releases by their publish times.

A frozen install in a pnpm 11 or 12 project checks the versions in the lockfile, by [[vendor/aube/crates/aube-resolver/src/locked_versions.rs#LockedCheck]]. A young version is refused there only if the registry dates the whole package, so an install accepts the lockfile that the one before it wrote.

The metadata that comes with Nub leaves out some dates that npm's registry has, so a date that is missing there says nothing about the registry.

## Importing another lockfile

`pnpm import` resolves the project again and prefers the versions of the lockfile it reads. A limit and `trustPolicy: no-downgrade` hold for the result, and `trustLockfile` doesn't change that.

`package-lock.json` has a `tool` that is too young, and the project asks for it by a range:

| Settings | pnpm 10 | pnpm 11 and 12 |
| --- | --- | --- |
| none | keeps it | takes the older one, by their default of a day |
| `minimumReleaseAge` | takes the older one | takes the older one |
| none, and no version in the range is old enough | keeps it | keeps it |
| `minimumReleaseAge`, and no version in the range is old enough | error, no lockfile | error, no lockfile |

With `minimumReleaseAgeStrict: false`, pnpm 11 and 12 keep the version in the last row too. Then pnpm 11 adds it to `minimumReleaseAgeExclude`. A version with weaker evidence than an earlier one is an error in pnpm 10, and pnpm 11 and 12 go back to that one.

`nub import` converts the lockfile and changes only what a setting refuses, so an import that nothing refuses holds the versions it read. [[vendor/aube/crates/aube/src/commands/imported_versions.rs#replace_refused_versions]] checks them by the rules of the project's pnpm and resolves the names that didn't pass once more. A project that is pinned to Nub isn't checked.

The rest stays because a resolve prefers the versions in a lockfile, the highest first. Where the limit refuses the highest, the next one comes before a version that the lockfile doesn't have. pnpm does the same, and so do `nub dedupe` and a limit that gives way.

## Changelog

Revision history.

- 2026-12-23 — Initial publication.
