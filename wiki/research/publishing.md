# What a publish sends, and where to

npm and pnpm agree on most of what `publishConfig` does, and differ on what is taken out of a published `package.json`, on dist-tags and on which registry wins.

Read from the source of npm 12, pnpm 10, 11 and 12, and measured with npm 11.21 and 12.2 and pnpm 10.34, 11.29 and 12.30 against five local registries, each with a token of its own.

## The registry of a package

A registry that is set for the scope of a package comes before `--registry` in every tool, so a private package can't reach another registry through an option.

[[vendor/aube/crates/aube/src/commands/exportable_manifest.rs#publish_registry]] is the one place that decides. It takes the first of these:

1. `publishConfig["@acme:registry"]`, for a package of that scope.
2. With `--registry`, the registry that the configuration has for the scope, such as `@acme:registry` in `.npmrc`, and otherwise the one of the option.
3. `publishConfig.registry`.
4. The registry that the configuration has for the scope, then the default one.

`nub publish` prints a warning when the registry of a scope overrules `--registry`, and names where it is set.

The tools don't agree on where `publishConfig.registry` stands:

| Set together | npm 11 and 12, pnpm 10 | pnpm 11 and 12 |
| --- | --- | --- |
| `publishConfig.registry` and `--registry` | `--registry` | `publishConfig.registry` |
| `publishConfig.registry` and a scope in `.npmrc` | The scope in `.npmrc` | `publishConfig.registry` |
| Both, and a scope in `.npmrc` | The scope in `.npmrc` | `publishConfig.registry` |

The token that is sent is always the one of the registry the package goes to.

`unpublish` takes the project's own package from the registry it is published to, as npm and pnpm 10 do. pnpm 11 and 12 read only `.npmrc` there. With `--registry`, Nub takes it from the registry that is named, so that a version published to the wrong place can be removed. `dist-tag` and `deprecate` read `publishConfig` in no tool.

A `registry` that is empty or isn't an address stops `publish` and `unpublish`, dry runs included, unless `--registry` or `publishConfig` names another. The usual cause is `registry=${VAR}` with the variable missing, and npm and pnpm stop there too. What reads from it, such as an install, stops as well, except in a Bun or Yarn 1 project, where it asks npm's registry as those tools do. What changes something there, such as `dist-tag add`, `deprecate` or `token revoke`, and `login`, stops in those too. An empty `@acme:registry` only takes back the one of an earlier file, as in npm.

## The dist-tag

`--tag` comes first, then `publishConfig.tag`, then the `tag` setting, then `latest`.

The setting is read from where the project's package manager keeps it: `.npmrc` for npm and pnpm 10, `pnpm-workspace.yaml` for pnpm 11 and 12.

pnpm 11 and 12 ignore `publishConfig.tag`, and pnpm 10 ignores it with `-r` and `--filter`. Nub reads it in every project. npm documents the field as a way to keep a version from being tagged `latest`, and a version that did become `latest` has already reached whoever installed it.

## The published manifest

pnpm publishes another `package.json` than the one in the project, and npm publishes it as it is.

[[vendor/aube/crates/aube/src/commands/exportable_manifest.rs#export_manifest]] makes it for `pack` and `publish` alike. In every project:

- `catalog:` and `workspace:` become the ranges they stand for.
- `jsr:^1.0.0` for `@std/fs` becomes `npm:@jsr/std__fs@^1.0.0`. npm can't read a `jsr:` range.
- The fields that `publishConfig` may replace are replaced.

In a pnpm project it also leaves out `pnpm`, `packageManager`, and the scripts that only run while a package is packed or published: `prepublishOnly`, `prepack`, `prepare`, `postpack`, `publish` and `postpublish`. Others, `prepublish` among them, stay, and so does an emptied `scripts`. With `skipManifestObfuscation`, a setting of pnpm 11 and 12, only `pnpm` is left out.

pnpm 11 and 12 also write a `bin` or `repository` given as a string out as an object. Every installer reads both forms, so Nub leaves them.

## Changelog

Revision history.

- 2026-12-23 — Initial publication.
