# Cached package metadata right after a publish

Package managers keep the metadata of a package for a while, and a version that was published since isn't in it. This records which commands ask the registry again, and when Nub does.

Measured on Linux on 2027-01-02 with npm 12.2.3, pnpm 10.34.11, 11.29.2, and 12.31.0, and Bun 1.5.0, against a local registry. Each command ran right after a publish, with the metadata from before in the cache. pnpm's rule was read in `pnpm11/resolving/npm-resolver/src/route.ts` at `github.com/pnpm/pnpm`.

## What each tool asks

pnpm 10 asks the registry every time. npm goes by the registry's `Cache-Control`, and Bun too, but for five minutes at most and without a header.

npm's registry sends `max-age=300`. In this table "asks" means that the command got the version that had just been published.

| Command | npm, `max-age=300` | npm, no header | pnpm 10 | pnpm 11 and 12 | Bun |
| --- | --- | --- | --- | --- | --- |
| `add` with a tag, a range, or no version | the cache | asks | asks | the cache | the cache |
| `install` of a tag, without a lockfile | the cache | asks | asks | the cache | the cache |
| `update` | the cache | asks | asks | the cache | asks |
| `outdated` | asks | asks | asks | asks | the cache |
| `view` | asks | asks | asks | asks | asks |
| `dlx` with `@latest` | asks | asks | asks | the cache | asks |

pnpm and Bun take an exact version that the cache has from there, and ask for one that it lacks. npm fails for the latter while its copy is fresh. If the registry can't be reached, all of them go by the cache.

pnpm 11 and 12 have a release age limit of 24 hours by default, which a new version doesn't pass anyway. A document that was saved after the cutoff can't lack an older version, so they don't ask. With the limit turned off they ask like pnpm 10. Two exceptions are pnpm 12's `dlx`, and a range in pnpm 12 whose document came without an `ETag` and is younger than five minutes.

## What Nub does

A command that means the newest version of a package asks the registry about it. The cache's age doesn't count then, and with an `ETag` an unchanged document isn't sent again.

- `add`, `add -g`, and `dlx` ask unless the version is exact, and so do `view` and `outdated`.
- `update` asks about each of the project's dependencies that it may move, and about an indirect one that it names.
- `install` asks about a dependency on a tag such as `latest`, where no lockfile has a version for it. It doesn't for a range, or for what packages depend on, because installing twice in a row would send hundreds of requests.
- If the registry doesn't answer, a fresh cached document still does.
- `--offline` and `--prefer-offline` mean the newest version in the cache.

[[vendor/aube/crates/aube-registry/src/client/request.rs#RegistryClient#ask_for_newest]] has the rule. Without it, a cached document is fresh for the registry's `max-age`, or for 30 minutes.

## Changelog

Every revision to this document, with the date and what changed.

- 2027-01-02 — Initial publication.
