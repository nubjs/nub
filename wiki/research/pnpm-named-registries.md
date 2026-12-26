# How pnpm records the registry a package comes from

A pnpm project can ask a registry of its own for a package, and two registries can have the same name and version. This records where pnpm keeps the registry, release by release, and how Nub does.

Measured on pnpm 10.34, 11.4, 11.15, 11.20, 11.28, 11.29 and releases from 12.0 to 12.30 with one local registry for each name, and read in `pnpm11/deps/path/src` and `pnpm/crates/deps-path/src` at `github.com/pnpm/pnpm`.

## What a project writes

`namedRegistries` in `pnpm-workspace.yaml` gives a registry a name, and a specifier that starts with that name asks it. pnpm reads it from 11.1 on.

With `namedRegistries: { work: 'https://npm.example.com/' }`, a project can ask for:

| Dependency | Package | Range |
| --- | --- | --- |
| `"tool": "work:^1.0.0"` | `tool` | `^1.0.0` |
| `"tool": "work:tool"` | `tool` | the `latest` tag |
| `"renamed": "work:tool@^1.0.0"` | `tool` | `^1.0.0` |

A catalog entry and an override can say the same. `gh:` (GitHub Packages) is there without a declaration, and from 11.20 on so is `npmjs:`, which stays with the public registry when the project uses a mirror.

pnpm 11.23 moved the names into `registries`, where the entry of an address has a `prefix` beside its `scopes`. `namedRegistries` still counts for names that no entry has.

## What the lockfile holds

pnpm 11.20 put the registry in the package's key. Earlier releases wrote the plain key and the address of the archive.

| pnpm | `packages` key | Version in an importer or a snapshot | Address |
| --- | --- | --- | --- |
| 11.1 to 11.19 | `tool@1.1.0` | `1.1.0` | always |
| 11.20 and later, 12 | `tool@work:1.1.0` | `work:1.1.0` | only where it isn't the usual one |

`lockfileVersion` is 9.0 for both. Every release reads the older form, pnpm 10 among them, which has no `namedRegistries`. pnpm 10.34, 11.4 and 11.15 refuse a frozen install of the newer one, with `Couldn't get tarball URL from dependency path`. pnpm 11.20 and later keep an older file as it is until they write it for another reason.

What is built from the key has the registry too: a peer suffix (`page@1.0.0(tool@work:1.1.0)`), the key in the `time` block, and the folder in the virtual store (`tool@work+1.1.0`). The `catalogs` block has `work:1.1.0` in pnpm 12 and `1.1.0` in 11.

A package with such a peer gets a `version` line in `packages`, although its own key says it. pnpm writes one for every key with a colon, so also for a peer from a folder or an archive.

A name that the settings don't declare is an error in every release that writes the key, since nothing else in the file has the address.

## One name for each registry

Since 11.28.9 and 12.16, pnpm looks for the registry's name by its address, and no longer in the specifier. So a scope that `.npmrc` sends to a named registry has the name in its keys too.

With `namedRegistries: { zed: R, work: R }` and `@own:registry=R`, where `R` is one address:

| Dependency | Key before | Key since |
| --- | --- | --- |
| `"@own/lib": "^1.0.0"` | `@own/lib@1.1.0` | `@own/lib@work:1.1.0` |
| `"tool": "zed:^1.0.0"` | `tool@zed:1.1.0` | `tool@work:1.1.0` |

Of several names for one address the alphabetically first counts. `gh` and `npmjs` count only where the project declares them. A package from the default registry has a plain key, also for a specifier that names that registry. Only pnpm 11.28.9 and 12.16.0 gave it the name.

A frozen install takes the older keys and leaves them as they are. Any other install writes the newer ones with the versions that were locked.

pnpm 12 approves the build of such a package by its key only, as below. So `'@own/lib': true` stops being an approval once the key has the name.

## Where Nub keeps it

In memory the key always names the registry, whatever the file looks like, so edges, peer suffixes and folder names follow without a second field.

[[vendor/aube/crates/aube-lockfile/src/registries.rs]] does the translation. A plain key gets the registry when the package's address is in it and a dependency asks it for the package. The address alone isn't enough: a project can declare the registry that it also uses for everything else.

The writer uses the form of the project's own pnpm. Where the project declares none, the file keeps its form and a new file gets the older one, which every release reads.

[[vendor/aube/crates/aube-registry/src/client/request.rs#RegistryClient#in_key]] has the rule for the one name of a registry, and [[vendor/aube/crates/aube-lockfile/src/registries.rs#keys_go_by_address]] says which projects follow it. A resolve spells the keys of the lockfile it starts from that way before it compares anything. A frozen install doesn't, so an approval by name goes on counting there.

A version has its registry only in a key or an edge. [[vendor/aube/crates/aube-util/src/named_registry.rs#plain_version]] takes it off for ranges and rules: patches, overrides, `minimumReleaseAgeExclude` and advisories name `tool@1.1.0` and mean it from either registry, as in pnpm.

A request for a package takes a [[vendor/aube/crates/aube-registry/src/package.rs#RegistryPackage]], which is the name with the registry. A plain name doesn't convert to one, so a caller has to say which registry it means.

## One name and version from two registries

From pnpm 11.20 on, both are installed side by side. The older form has one key for them, so only one can be recorded.

Beside `"tool": "work:1.0.0"`, a public package that depends on `tool@^1.0.0` gets the public `tool` in pnpm 11.20 and later. In a project on an earlier release Nub gives both the one from the named registry and warns with `WARN_NUB_NAMED_REGISTRIES_MERGED`. pnpm 11.4 and 11.15 give both the public one.

The packages are merged before peers are resolved, so a peer suffix can't tell them apart either.

A version that one registry gave comes before a newer one when another is asked for the same name, because pnpm weighs versions by name alone.

## A switch to another package manager

Only a pnpm project has names for registries. `nub pm use` stops for every other target, a project of Nub's own included, and changes nothing. It could rename the lockfile to `nub.lock`, but the next `nub add` would fail on `work:^1.0.0`.

[[crates/nub-cli/src/pm_engine/use_align.rs#refuse_registry_names]] has the message. The ranges of the projects and of the catalogs count without a lockfile too; an override's and a published package's are read from the lockfile.

A scope isn't affected, even where its registry has a name, because `.npmrc` can send it to the same address.

## An archive by its address

A project can depend on the address of an archive that is on its own registry, such as `https://registry.npmjs.org/tool/-/tool-1.0.0.tgz`. pnpm locks the package's version for that. The others lock the address.

Measured with pnpm 10.34, 11.29, and 12.30, npm 11.21 and 12.2, Bun 1.3.14 and 1.5.0, and Yarn 1.22:

| | The locked package | Beside a range that the version satisfies |
| --- | --- | --- |
| pnpm | `tool@1.0.0`, with the address only as the project's specifier | the same package |
| npm | `resolved` has the address | the same entry |
| Bun | `tool@https://…` | an entry of its own for the range |
| Yarn 1 | an entry for the address | an entry of its own for the range |

Bun installs from a lockfile with one entry for both, too, and `npm ci` from one without `resolved`.

So a conversion writes the form of the new package manager ([[vendor/aube/crates/aube-lockfile/src/registry_archives.rs#LockfileGraph#lock_archives_by_address]], [[vendor/aube/crates/aube-lockfile/src/registry_archives.rs#LockfileGraph#lock_archives_by_version]]), with one entry for everybody who depends on that version. An address that an override has counts as well.

## Approving a build

pnpm 12 reads a package's name in `allowBuilds` as the configured registry's package. One from a named registry is approved by its key, `tool@work:1.0.0`.

| `allowBuilds` | pnpm 11 builds | pnpm 12 builds |
| --- | --- | --- |
| `tool: true` | both | the configured registry's |
| `tool@1.0.0: true` | both | the configured registry's |
| `tool@work:1.0.0: true` | nothing: it's an error | the named registry's |
| `tool: false` | neither | neither |

A denial by name holds for both in either major. Nub follows the major that the project declares, and pnpm 11 where it declares none. [[vendor/aube/crates/aube-util/src/engine_context.rs#EngineContext#approves_builds_by_registry]] decides it.

## Changelog

Revision history.

- 2026-12-22 — Initial publication.
- 2026-12-23 — Added what a switch to another package manager does.
- 2026-12-24 — Added how each package manager locks an archive on the registry.
