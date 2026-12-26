# Which package a dependency gets beside an alias

An alias such as `"lodash": "npm:lodash-es@^4"` puts one package into the folder of another. What a package gets that needs the real `lodash` depends on the package manager.

Measured with small fixtures on pnpm 10.34, 11.29 and 12.30, npm 11.20, Bun 1.4 and 1.5, and Yarn 1.22 and 4.19: fresh, from a frozen lockfile, and again after the project changed. The project aliases `inner` to `alt` in the examples below.

## A dependency

pnpm and Yarn give every package the one it names. For npm a package is what its folder is called, so an alias answers for the name as well.

| The graph | pnpm, Yarn | npm | Bun |
| --- | --- | --- | --- |
| Needs `inner`, beside the project's alias | `inner` | `alt`, if its version is in range | The same as npm |
| The same, with a lockfile already | `inner` | `alt`, if its version is in range | `alt`, if its version is in range |
| Needs `inner`, once the lockfile has the alias of another package | `inner` | `alt`, if it's in the root and in range | `inner` |
| Is an alias to `alt` itself, beside the real `inner` | `alt` | `inner`, if its version is in range | `alt` |

npm's answers are for a package that it finds from the place it's looking for one, which is mostly the root. Where the root has another version of `inner`, `alt` and the real one go below the packages that need them, and each gets its own.

Without a lockfile, Bun asks for a version of a name and takes whatever package it has already placed under it. Where two packages below the project's own dependencies compete, the first response from the registry decides, so its answer can change from one run to the next. With a lockfile, a dependency keeps the package it has there. A new one takes an alias that one of the projects declares, whatever project it's in, and looks any other package up by its own name. The root's own dependencies don't follow the alias of another project, and an override that names the package comes before the alias.

`async` 2 beside `"lodash": "npm:lodash-es@4.17.21"` is a common shape: under pnpm and Yarn it loads `lodash`, under npm and a fresh Bun install `lodash-es`.

## A peer

An alias provides a peer of its name, like any other package, to what is below the project or package that has it.

All of the tools agree on that part, since the peer asks for whatever its surroundings have under the name. Where nothing on the path provides a required peer, they differ:

| `alt` as `inner` is only elsewhere in the graph | pnpm | npm | Bun | Yarn |
| --- | --- | --- | --- | --- |
| The peer of a project's own dependency | Installs `inner` | Installs `inner`, before anything deeper | Takes `alt` | Installs nothing, and the package finds `alt` |
| The peer of a deeper package | Installs `inner` | Takes `alt` | Takes `alt` | The same |

Yarn's answer is not a choice of its own. It moves `inner` to the top of `node_modules`, where every package looks last. If the real `inner` is there too, the more common of the two gets the place.

An optional peer doesn't bring a package in. pnpm binds it to an `inner` that something else installs. It takes an alias from elsewhere only where another package of the project has bound that one from its parent. npm and Bun take any, and under Yarn it finds what a required one would.

The other way round, the alias tells pnpm which version of `alt` the graph has. A missing peer `alt` gets the same version, required or optional, and pnpm installs it under its own name as well.

## When the alias goes away

A lockfile keeps a version that still fits, and an alias can leave one behind that belongs to another package.

| Who asks for the name after that | pnpm 11 and 12 | pnpm 10 | npm and Bun | Yarn |
| --- | --- | --- | --- | --- |
| The project, for the plain package or a new target | What it asks for | What it asks for | `alt`, while its version fits | What it asks for |
| A package that was beside the alias and needs `inner` | `inner` | `inner` | `alt`, while its version fits | `inner` |
| The same package, with a required peer | `inner` | `alt` | `alt`, while its version fits | Nothing, as Yarn installs no peer |
| A package whose dependency an override had aliased | `inner` | `alt` | `alt`, while its version fits | `inner`, in Yarn 1 `alt` |

## When an override changes a project's own dependency

An override can make `inner` an alias, name another target, or go away, while the range in `package.json` stays the same.

| The override | Bun 1.5.0 | Bun 1.3.14 | npm 11.20 |
| --- | --- | --- | --- |
| Comes, or names another target | The new target | The new target | What the lockfile has. For a dependency of the root, npm refuses the override |
| Goes | `inner` | The old target, while its version fits | The old target, while its version fits |
| Has a range that the dependency isn't in | No change | No change | No change |

## How Nub looks a package up

Nub follows the project's package manager while the alias is there. A project always gets the package it asks for, and under pnpm's rules nothing stays on an alias that is gone.

A lookup by name alone would find either package, so each one also says which package it wants:

- [[vendor/aube/crates/aube-resolver/src/resolve/driver.rs#ResolveDriver]] compares the package behind a version it has already settled, and behind one the lockfile has, with the one a dependency asks for. `is_settled_package` and `is_wanted` hold the exceptions for npm and Bun.
- Under npm's and Bun's rules a project's dependency stays on an alias that the lockfile gave it only if the same override applies now as did then. `package-lock.json` records no overrides, so one that is there counts as new, and Nub installs what it names as soon as it resolves the project again.
- A nested override can reach a package that is resolved already, and what is below it is then resolved again. It stays the package it was, which under npm's rules isn't always the one that the second path asks for (`look_up`).
- An edge in Nub's graph gives an aliased child's version and mostly not its package. [[vendor/aube/crates/aube-resolver/src/locked_index.rs#LockedIndex]] finds it among the locked packages, and the edge carries it from there on.
- Under pnpm's rules a dependency that is new takes a version the lockfile has of its package, also when that is there under another name. So does a missing peer, from the graph or the lockfile, as in [[research/pnpm-version-choice#Which version a range takes under pnpm#Required peers that nothing provides]].
- The search for a missing peer leaves aliases out under pnpm's rules, as [[research/pnpm-peer-copies#How many copies of a package pnpm installs#Hoisting a missing peer]] describes. A peer that an alias provided is bound again on each resolve. pnpm 11, and 12 where another version could take its place, keep it as long as the alias's package is in the tree at all, under whatever name. The version that the lockfile has for such a peer is the alias's, so Nub doesn't ask the registry for it under the peer's own name (`is_aliased`).
- From a `yarn.lock`, a missing peer does get an alias when no other package has the name (`peer_candidates`).

## Two packages of one name and version

Nub's graph keys a package by the name it's installed under and its version. An alias can share both with the package whose name it uses: `inner` and `npm:alt` may both be at 1.1.0, as with a fork that keeps the version of the original.

Each of the two needs its own files, links, and lockfile entry:

- [[vendor/aube/crates/aube-lockfile/src/registries.rs#LockfileGraph#tell_aliases_apart]] gives the alias a key that says what it stands for, `inner@npm:alt@1.1.0`, and the real package the plain one. Of two aliases with different targets, both say it. An alias that shares its key with nobody keeps the plain one, so its folder in the virtual store stays where it was.
- The keys follow from the packages in the graph and not from the order in which they were found. The resolver and the reader of each lockfile format call it last. As long as a graph is compared or merged with an older one, both use the older one's keys (`tell_aliases_apart_beside`), so a key means one package in the two of them.
- A key also names the package's folder in `node_modules/.store`, where a project has its own copies. The state of the last full install says which of them have changed. An install of some projects leaves no such state, so the next one takes a folder only if the `package.json` in it has the right name (`holds_another` in [[vendor/aube/crates/aube/src/commands/install/materialize.rs#plan_virtual_store]]).
- An archive is fetched before the keys are final. Until then it goes by [[vendor/aube/crates/aube-lockfile/src/registries.rs#LockedPackage#archive_key]], which names the package in any case.
- `pnpm-lock.yaml` has one entry per package, and the dependency on an alias has `alt@1.1.0` as its version. `nub.lock` gives an alias an entry of its own with `aliasOf`. One that was told apart is written there as pnpm writes it.
- The lockfiles of npm, Bun, and Yarn say for each folder or range which package it has, so nothing changes in them.

## Changelog

Revision history.

- 2026-12-26 — Added how an alias is told from the package of its name and version, that npm shares a package only where it finds it, and that Bun goes by a project's alias with a lockfile too.
- 2026-12-25 — Added that a missing peer takes the version its package has under another name.
- 2026-12-24 — Added what a nested override does to an alias that it reaches on a second path.
- 2026-12-23 — Added what an override does to a project's own dependency, measured on Bun 1.5.0 and 1.3.14 and npm 11.20.
- 2026-12-23 — Initial publication.
