# How many copies of a package pnpm installs

A package with peers gets one directory per distinct set of resolved peers, so the count decides how many module objects a project loads. This records what keeps pnpm's count low, and how Nub's compatibility database stays out of it.

Read from pnpm's source, in `pnpm11/installing/deps-resolver/src` and `pnpm/crates/resolving-deps-resolver/src` at `github.com/pnpm/pnpm`, and checked with lockfile-only fixtures on pnpm 10.27, 11.28 and 12.17.

## Binding from the path

A peer binds to the nearest provider above the package: an ancestor, the importer, then the workspace root.

Which provider a package sees depends on how it was reached, so one package can bind differently on different paths. Each distinct result is a separate entry in the lockfile, written `name@version(peer@version)`. `resolvePeersFromParents.ts` does the binding, and an out-of-range provider still binds, with a warning.

Nub shares one package among all projects, and the resolver installs a missing peer as a dependency of the package that needs it. `provider` on [[vendor/aube/crates/aube-resolver/src/peer_context/bind.rs#Binding]] therefore tells a dependency from a copy that is only there for a peer. A dependency above the package wins whatever its version. A copy hoisted for another package's peer gives way when it is out of range, to the package's own and under pnpm 11 to a version in range from elsewhere in the graph, because pnpm installs neither when the ranges exclude each other.

A name that is also in the package's own `optionalDependencies` is no peer, unless the project ignores that dependency. The package keeps its own version whatever sits above it, and the lockfile lists no peer of that name. One in its `dependencies` is less simple.

## A dependency that is also a peer

A package can depend on a name that it declares as a peer too, as `ajv-formats` does with `ajv`. npm, Bun and Yarn 1 always install the dependency. pnpm and Yarn 2 and later let the peer take its place in some cases.

In pnpm it turns on whether the peer is required, on `auto-install-peers`, and on the release (`getPeerShadowedDependencies`):

| The peer | `auto-install-peers` | The peer takes the dependency's place |
| --- | --- | --- |
| Required | On | Always. pnpm installs what the peer's range asks for, so a peer on `*` brings the highest version there is |
| Optional, pnpm 11.28 and later, 12.7 and later | On | When the name is in scope |
| Optional, pnpm 10, up to 11.27, and 12.0 to 12.6 | On | Always. Where nothing provides the peer, pnpm installs neither |
| Either | Off | When the name is in scope |

A name is in scope when the project depends on it, or a package above the parent of this one does. A dependency of the parent itself is not enough, nor is a version that is only installed for another package's peer, or, in another project, one that the workspace root has.

pnpm answers this once for the whole workspace, since it resolves the dependencies of a package once (`compareChildrenResolutionOwners`). The shallowest path to the package decides, then the first project, then the names on the way. Once the peer has the dependency's place, it binds to the nearest provider like any other, and that can be the parent's.

The lockfile tells the two apart. A dependency that stays is among the `dependencies`, and the package's key does not name it. An optional peer that took its place is among the `optionalDependencies` and in the key.

What provided the peer can go again, while the lockfile still has the peer's version for the package:

| The peer | `auto-install-peers` | The package has a dependency of that name too | The package has the peer alone |
| --- | --- | --- | --- |
| Required | On | The peer's version stays | The peer's version stays |
| Optional, pnpm 11.28 and later, 12.7 and later | On | The dependency is back, at a version the lockfile has in its range | The version stays, in pnpm 12.30 as long as something else needs it |
| Optional, earlier pnpm | On | The peer's version stays | The peer's version stays |
| Either, except 12.0 to 12.6 | Off | The dependency is back | The version goes, unless something else needs it |

To see a dependency in a peer of the lockfile, pnpm reads the package's manifest. [[vendor/aube/crates/aube-resolver/src/resolve/driver.rs#ResolveDriver]] does so once the peer can have lost what provided it (`lost_provider`). That is when a project or a package that depended on the name no longer does and none of the versions that the lockfile has for this peer is still in the tree. It is also when the name was in scope of the package in the lockfile and isn't where the package is reached now. The dependency is then resolved like any other, and the rules above decide between it and the peer.

A project of the workspace can provide a peer too, and the lockfile then has a `link:` in the place of a version. No pnpm keeps such a link once the project that had the `workspace:` dependency drops it. The package gets its own dependency back, a required peer is installed from the registry, and an optional one is left out. Before 11.28 and 12.7 pnpm leaves out both the link and the dependency, and Nub installs the dependency there as it does on a fresh resolve.

[[vendor/aube/crates/aube-resolver/src/peer_context/own.rs#take_own_peers]] follows these rules, and leaves the peers that a dependency stands for out of the graph while the others are bound. It differs in one case. Where early pnpm installs neither, Nub keeps the dependency, because the package loads it at run time.

Yarn 2 and later goes by the parent alone. What the parent has replaces the dependency, in range or not. A version that only the project has does not reach a package one level further down.

## An override of a peer

pnpm applies an override to a package's `peerDependencies` as it does to its `dependencies`, and its lockfile lists the range that comes out. The package then accepts what the override installs.

| The override's value | What the lockfile lists for the peer |
| --- | --- |
| A version, a range or `workspace:` | That value |
| `catalog:` | The range the catalog has |
| A tag, an alias or another source | The range the package declares |
| `-` | Nothing |

A value of the third kind gives the peer no range (`isValidPeerRange`). It still decides what is installed for a required peer that nothing provides, though before 11.18 pnpm installed such a peer by its declared range.

Two cases depend on the release. A removed peer that is optional stayed as one of any version before 11.28 and 12.7. A peer that a package names only in `peerDependenciesMeta` is always listed as `*`, and an override can remove it since 11.28.6 and 12.11.

`listed_peers` on [[vendor/aube/crates/aube-resolver/src/resolve/driver.rs#ResolveDriver]] does this for packages from the registry and from elsewhere. A lockfile keeps the result and not the manifest's range, so a package with a peer whose override has changed is read from its manifest again. The lockfiles of npm and Bun list what the manifest does.

## Hoisting a missing peer

A peer no parent provides is hoisted to the importer from the versions the graph already holds, and required peers and peers some package bound from a parent go before optional ones.

`hoistPeersToImporters` in `resolveRootDependencies.ts` repeats these steps until a round hoists nothing, since a hoisted provider's own peers can then be missing too:

1. Required peers, until none is left, each at the highest version that satisfies every range.
2. `addResolvedPeerProviders`: the provider of a peer that a package bound from a parent becomes a provider for the rest of the importer. When the optional step below hoists another version of the same name, this one stays.
3. One round of `getHoistableOptionalPeers` from `hoistPeers.ts`, again the highest version that satisfies every range. A candidate is passed over when the importer provides one of its own peers at a version outside the range (`peersAcceptProvidedVersions`), from 11.28.1 and 12.8 on. Up to 12.14 a peer doesn't count there while a dependency of the candidate's own stands in for it.

A peer gets its version in the round that first misses it. What a package needs that is hoisted then is missing only from the next round on, so its ranges have no say in a version that is there already. After an optional peer is hoisted, pnpm 9.7 to 11 ask in the next round only for what that package and the ones below it miss, in their ranges alone. pnpm 12 adds those ranges to the ones it had, and pnpm 9 before 9.7 hoists optional peers once. Nub keeps a peer that the lockfile has, so [[vendor/aube/crates/aube-resolver/src/peer_context.rs#hoist_missing_peers]] remembers what the importer would have got for it.

What is hoisted is installed in the project, so it finds its own peers there and nothing that the package asking for it depends on. `vite` depends on `postcss` and has an optional peer `sugarss`, which peers on `postcss`. The `sugarss` that a project gets for `vite` takes the project's `postcss`. Nub has it below `vite`, and passes over the `postcss` of `vite` there if that is out of range for `sugarss`.

Every project also sees what the workspace root got for the root's own packages (`getRootPkgsByName` in `resolvePeers.ts`). Nub hoists that into the root where a package in another project has no provider otherwise.

A package behind an alias is no candidate in steps 1 and 3, since it is another one than the peer names. In step 2 it is one, because a package bound it under that name. [[package-aliases]] has the rest.

Step 2 takes a provider in any range. Nub leaves out one that is out of range for the package that bound it, as a package elsewhere in the project would then get a version that doesn't fit either.

The workspace root comes first for a required peer. A member whose package requires one gets the version the root itself depends on, in range or not (`workspaceRootDeps` in pnpm 10, `pickHoistedPeerSpec` in 11), unless the root's range admits another that the member [[pnpm-version-choice#Required peers that nothing provides|has reasons for]]. Step 1 looks at the graph only when the root has none. The root's version is hoisted into the member like any other, so an optional peer of the same name there binds it too.

pnpm 9 and 10 ignore the range in step 1 and take the highest version there is. Only a range that is one version, such as an override's, gets that version from 10.30.2 on (`isExactVersion` in `hoistPeers.ts`). Nub does the same under both majors, for a package that isn't locked or whose copies all have that version. For the packages a member depends on itself, Nub follows whichever major the project pins, and 11 when it pins none. Below them it always stays in range.

A required peer is missing when some path from a project leads to the package with nothing above it that has the name. One project can lack what the next one has, so `take_missing_peers` on [[vendor/aube/crates/aube-resolver/src/resolve/driver.rs#ResolveDriver]] decides it on the finished tree, for every project. In npm and Bun projects the first path to the package decides, except for a peer in a Bun workspace that names one of its projects.

The root does not count as a provider while an optional peer is hoisted. From 11.18 on, the range that the root asks for bounds the versions (`getRootRange`), that of its catalog entry if it names one. With `^1.0.0` in the root, locked at 1.1.0, a member's peer takes the 1.2.0 that another member has. A root that asks for 1.1.0 itself leaves only that. A range that has nothing in common with the peer's doesn't count, and earlier releases take the highest in range whatever the root has. A root version out of range is bound only if nothing can be hoisted. A member with `vite` 8, which peers on `esbuild` 0.27 or 0.28, therefore binds the 0.28 that `tsx` brings, beside a root that depends on 0.25.

In all of this the root has only what its manifest names. pnpm notes that before it installs anything for a peer. So a version that is there for a package of the root goes ahead of nothing and bounds nothing: beside a root that got 1.2.0 this way, a member's optional peer takes 2.0.0 if another project has it. It does count in step 3, where a candidate is passed over if one of its own peers doesn't admit what the root got.

[[vendor/aube/crates/aube-util/src/engine_context.rs#PeerHoisting]] names each set of rules, and the project's package manager and its major pick one. The last three are described under [[research/pnpm-peer-copies#How many copies of a package pnpm installs#Projects npm, Bun and Yarn manage]]:

| Rules | A required peer takes | An optional peer takes |
| --- | --- | --- |
| `Pnpm11`, also for a project that pins no version | The root's version, else the highest in range | The highest in range that the root's range admits, else the root's version |
| `EarlyPnpm11`, for 11.0 to 11.17 | The root's version, else the highest in range | The highest in range, else the root's version |
| `Pnpm10` | The root's version, else the highest there is | The highest in range, else the root's version |
| `Npm` | The root's version if in range, else the highest in range | The same, else the root's version |
| `Bun` | The root's version, else the workspace's project of that name, else the highest in range | The same |
| `Placed` | The copy the lockfile recorded, else the highest there is | The copy the lockfile recorded, else the root's version |

The whole sequence runs when either `auto-install-peers` or `dedupe-peer-dependents` is on. Step 2 needs `auto-install-peers`, and so does the graph-wide search for missing required peers behind step 1, which otherwise sees only the peers reported up from a package's own path. With it off, a version that only the lockfile still has is hoisted for no peer, except by the first releases of pnpm 12.

The order decides the version. `styled-jsx` declares an optional `@babel/core` that accepts anything, and `@angular/compiler-cli` brings 8.0.1. pnpm 11.28 and 12.17 agree on all three of these:

| Beside `styled-jsx` and `@angular/compiler-cli` | `styled-jsx` binds |
| --- | --- |
| Nothing else | `@babel/core@8.0.1` |
| `babel-plugin-styled-components`, whose `@babel/plugin-syntax-jsx` requires `^7` with nothing providing it | `@babel/core@7.29.13` |
| `@vitejs/plugin-react`, which holds 7 and has plugins binding it | `@babel/core@7.29.13` |

This is what removes most copies, because a package no longer differs by whether its path happened to include the provider:

| Project | pnpm 10 | pnpm 11 and 12 |
| --- | --- | --- |
| `my-bad` and `vitest`, where only `vitest` brings `vite` | `my-bad@0.2.11(vite@7.3.7)` | `my-bad@0.2.11(vite@7.3.7)` |
| `debug` and `chalk`, where only `chalk` brings `supports-color` | `debug@4.4.1` | `debug@4.4.1(supports-color@7.2.0)` |

`debug` names `supports-color` only in `peerDependenciesMeta`, which is where the majors differ.

## A peer that the root has from a path

A folder or an archive of the workspace's root is the root's alone in pnpm 11.18 and later. Another project that misses the peer gets the registry's package, in the version of what is at that path.

Hoisting copies the root's specifier into the other project, where a path leads somewhere else. So pnpm replaces it by the version found there (`getHoistableRootDeps`, pnpm/pnpm#13387). A registry package in one project has a peer on `^1.0.0` here, the root has 1.1.0 of it, and the registry's highest is 1.2.0:

| The root has it from | pnpm 10, 11 up to 11.17 | pnpm 11.18 and later | pnpm 12 |
| --- | --- | --- | --- |
| A folder (`file:`) | The install fails | The registry's 1.1.0 | The registry's 1.1.0 |
| A link (`link:`) | The root's copy | The registry's 1.1.0 | The registry's 1.1.0 |
| An archive | The install fails | The registry's 1.1.0 | The registry's 1.2.0 |
| Git, a URL, `workspace:*` | The root's copy | The root's copy | The root's copy |

The version of a folder counts whatever the peer's range is, and that of an archive in pnpm 11 only if it is in range. Without a version in the manifest the range decides. If nobody published the version, the install fails. Two things help then in pnpm 10, 11 and 12: declaring the dependency in the project that needs it too, or making it a project of the workspace that the root depends on with `workspace:*`. A path that an override gives is every project's.

pnpm 11.29 and 12.23 also began to refuse a lockfile in which a package from the registry gets a folder or an archive (`ERR_PNPM_LOCAL_SUBDEP_NOT_ALLOWED`), on frozen and plain installs. They allow it for a project of the workspace, for an override, and where the project that has the package reaches the same path.

An optional peer is where the releases disagree. pnpm 11 takes the registry's package if it has the root's version in range, and otherwise tries to link the root's copy, which 11.29 then refuses. pnpm 12 links the root's copy, and from 12.23 on refuses that lockfile on the next install. In both, another version that some project has from the registry counts beside an archive of the root, but not beside a folder. All of them accept a lockfile without the peer. The package still loads the root's copy then, since pnpm's store lies below the root's `node_modules`. It finds a folder or an archive of another project too, in `node_modules/.pnpm/node_modules`, but not what that project has from a `link:`.

[[vendor/aube/crates/aube-util/src/engine_context.rs#RootPathPeers]] says which rule a project's pnpm has. A project that pins no version gets pnpm 12's, and Nub's own projects keep the root's copy. [[vendor/aube/crates/aube-resolver/src/peer_context/root_path.rs#OwnPath]] is what the resolver, the hoist and the binding ask. Nub differs from pnpm in three places:

- An optional peer that only such a path provides stays out of the lockfile, and [[vendor/aube/crates/aube-resolver/src/peer_context/database.rs#DatabasePeers]] links the copy that pnpm would find. A conversion does the same with a required one, since it asks no registry.
- If a package of the root has such a peer, pnpm 12 lets that copy stand in for another project's without the peer ([[pnpm-peer-copies#Collapsing a subset]]), and refuses the result. Nub keeps the two apart.
- A path to a project of the workspace gives every project that project. pnpm accepts that in a lockfile, but takes the registry's package when it resolves.

A lockfile that has the root's copy keeps installing, as the project's pnpm decides about it. The next install that resolves something corrects it, and so does `--no-frozen-lockfile` where that pnpm refuses it.

## Collapsing a subset

With `dedupe-peer-dependents`, a variant whose dependencies and resolved peers all appear in a larger variant of the same package collapses into it.

`deduplicateDepPaths.ts` takes the variants from largest to smallest and `depPathCompatibility.ts` decides whether one fits in another. A dependency that differs must be a variant of the same package that fits in turn, so a child bound to another version of a peer keeps two variants apart. Ties go to the greater key, so a variant that fits two incompatible larger ones lands on the same choice on every machine. This catches what the hoist refuses: with `my-bad` in member `a` and `my-bad` plus `vite@5.4.0` in member `b`, `vite` is outside `my-bad`'s `>=6` range, so nothing is hoisted for `a`, and all three pnpm majors still write the single `my-bad@0.2.11(vite@5.4.0)`.

## What still splits

A package needs one copy for each set of peer providers that it, or anything below it, takes from above. Two consumers on different versions of such a peer need their own copies, and this is correct.

Two members on `react` 18 and 19 get two copies of `@tanstack/react-query`, and two members on `vite` 6 and 7 get two copies of `my-bad`, under pnpm and under Nub alike.

A peer's own peer splits a package the same way. Two members on `terser` 5.30 and 5.31 beside `vite` get two copies of `@vitejs/plugin-basic-ssl`, one bound to each `vite`, since a single copy would hand one member's plugin the other member's `vite`.

A package that declares no peers splits for what is below it. When `wrap` depends on `lib`, and `lib` peers on `react`, two members on `react` 18 and 19 get two copies of `wrap` as well as of `lib`. One `wrap` would lead both members to the same `lib`, and one of them would render through the other's `react`. The same goes for two dependencies of one project that each bring their own `react`.

A key names each peer once. When `wrap` peers on `react` 19 and the `lib` below it on 18, a project that has no `react` gets a version for each. Its `wrap` then has the same key as the one in a project on `react` 19, where both packages use 19. The copy that uses the version its key names stands for both. pnpm 10 to 12 end up there as well: they bind neither peer in the first project, which then takes the second project's copy.

Packages that peer on each other keep a copy for each set of providers as well. A key names such a peer without its own peers, so before 12.19 pnpm gave the copies one key and kept one of them. Since then `propagate_cyclic_external_peers` adds the peers that differ to the key, and so does Nub, whichever major the project pins. Under `dedupe-peers` pnpm still merges such copies, which leaves one project on the other's provider; Nub keeps them apart there too.

[[vendor/aube/crates/aube-resolver/src/peer_context/bind.rs#Binding]] works this out before it makes any copy: a peer escapes a package when the package or something below it declares the peer and nothing in between depends on it by name. A copy is then keyed by the package and the provider in scope for each peer that escapes it. Copies that turn out to lead to the same packages are merged, so the key can be finer than the result.

pnpm names every copy before `dedupe-peer-dependents` merges any, and so does Nub in [[vendor/aube/crates/aube-resolver/src/peer_context/name.rs#contextualize]]. A package whose `debug` had no `supports-color` keeps a plain name, though its edge then leads to the `debug@4.4.1(supports-color@7.2.0)` that replaced it.

npm, Bun and Yarn place one copy of `wrap` for the whole project, so a lockfile of theirs, and a fresh resolve in an npm or Bun project, splits a package only for the peers it declares itself.

## Resolving again from a lockfile

A locked package is reused with its dependencies, but its peers are bound again where the lockfile's own answer cannot stand for every importer.

pnpm binds every peer again. `getInfoFromLockfile` in `resolveDependencies.ts` drops every name in `peerDependencies` from the edges it reuses. The versions are not lost: the lockfile's packages are among the versions a missing peer is hoisted from, so a binding in range outlives the dependency that provided it. Newer releases take a version that only the lockfile holds when the tree they resolved has none in range (`lockfileOnlyVersions`). Older ones take the highest of both. [[pnpm-version-choice#Required peers that nothing provides]] has the releases.

Nub reuses one copy of a package for every importer, so keeping its peers would hand one member's binding to the rest. With `vite` 8 and `esbuild` 0.25 in one member, and `vite` 8 beside a package that brings `esbuild` 0.28 in another, both would bind 0.25, outside the `^0.27.0 || ^0.28.0` that `vite` declares. `recorded_binding` on [[vendor/aube/crates/aube-resolver/src/resolve/driver.rs#ResolveDriver]] sorts the peers a lockfile recorded:

| The recorded binding | What a resolve does with it |
| --- | --- |
| The same in every copy, and in range | Keeps it, unless an importer now depends on a version out of range, or the workspace root on one that is hoisted first, which it then binds. A recorded version that the root's range admits stays beside the root's own. In a pnpm project it also gives way to another version of the tree where [[pnpm-version-choice#Required peers that nothing provides]] says so. Under pnpm 9 and 10, a required peer whose range is one version is then looked for as in a package that isn't locked, so a project without its own still gets that version |
| Differs between copies, or out of range, and the lockfile holds a version in range | Binds it from the path. The highest such version is there to hoist, under later releases of pnpm only when the tree has none in range. A version taken this way for one peer doesn't count as in the tree for the next, so the order of the members doesn't matter |
| Out of range, and the lockfile holds nothing in range | Keeps a required peer. Binds an optional one from the path |
| For a peer named only in `peerDependenciesMeta`, under pnpm 9 and 10 | Binds it from the path, where it also finds what the project got for another package's peer. Those majors never hoist one for this package |

Keeping what every copy agrees on matters because the two tools do not always bind alike from nothing. pnpm 10 binds a missing required peer to the highest version in the graph, even one out of range, where Nub installs one in range. Binding everything again would then move peers and add packages on an unrelated edit.

A pnpm lockfile writes a resolved peer among the dependencies, so an edge can also be a dependency the package declares under the same name. The package's manifest is read for an edge that would go with nothing in range to replace it, and for an optional peer about to be replaced. The package's own optional dependency stays. Another dependency stays while the lockfile records it as one, under the rules for [[pnpm-peer-copies#A dependency that is also a peer]]: an optional peer that took its place is recorded as an optional dependency and bound again, and gives way to the dependency when nothing provides it any more. The key settles it for a required peer, which has the same section either way. What stays is held to the range the manifest gives it, since the recorded copy can be one another package provided. That takes the manifest of one version, which is one small request, and not the package's history. The resolve needs these manifests one after the other, so the first one it waits for has the others on their way too. Where one cannot be read, the section the lockfile records decides. The manifest is also read to tell a peer named only in `peerDependenciesMeta`, and for a package Nub's compatibility database names a peer of. Releases before 0.11 recorded those as the package's own optional peers, and one the manifest does not declare is dropped.

## Injected projects

With `dependenciesMeta.<name>.injected` a project gets a copy of another project of the workspace instead of a link, so that the copy sees the peers of whoever asked for it.

pnpm 10, 11 and 12 resolve such a copy like a package with peers, and Nub does the same in every project whose lockfile records peers. The lockfile has it as `file:ui(react@18.3.1)`, one for each set of peers. What it depends on goes by the project's own `package.json`, after overrides, `packageExtensions` and the pnpmfile. `injectWorkspacePackages` asks for a copy of every project, and a `file:` path to a project asks for one of it.

Most copies would load the same packages as the project itself, and `dedupeInjectedDeps`, which is on by default, makes those a link. [[vendor/aube/crates/aube-resolver/src/peer_context/copies.rs]] has the rule. Each dependency of the copy has to be a direct dependency of the project, as the same copy or as a larger one that has all it needs.

| `ui` | What the project that asks gets |
| --- | --- |
| Has no dependencies, or only ones without peers | A link |
| Has `react` as a peer, and the same version for its own work | A link |
| Has `react` as a peer, and another version for its own work | `file:ui(react@18.3.1)` |
| Has a dependency with that peer | `file:ui(react@18.3.1)` |
| Depends on another project of the workspace | `file:ui`: the lockfile writes that link in two ways, so it never counts as the same |
| Is published from another directory | `file:ui/dist` |

The link is made after the peers are bound and before equal copies are merged. A project that isn't resolved in this run, under `--filter`, is compared with what the lockfile has for it. With `sharedWorkspaceLockfile: false` every copy stays, because a project's own lockfile doesn't say what the others depend on.

A frozen install in pnpm compares the `dependenciesMeta` of each project with the lockfile, and a plain one resolves again only for a difference. Nub writes the field in `pnpm-lock.yaml` as pnpm does, and in `nub.lock` for the injected dependencies alone. A frozen install takes a lockfile that has the field nowhere, since versions of Nub before the copies were locked wrote none. It also takes a `nub.lock` with the other fields that pnpm has of a project. Up to 0.11.9, a switch from pnpm left them there.

npm, Yarn and Bun have nothing like it. Their lockfiles couldn't say which peers a copy has, so their projects get links.

[[vendor/aube/crates/aube/src/commands/inject.rs]] makes the files of a copy hard links to the project's own, as pnpm does, so a later build that writes to the same files reaches it at once. A copy made before a project's own scripts ran lacks what `prepare` builds. pnpm fills it again right after the scripts of the project it was copied from, before the scripts of the projects that depend on it, and so does Nub. A file that those scripts took away leaves the copy too. Files that a script adds or replaces later reach it with the next install, or under pnpm's `syncInjectedDepsAfterScripts`, which Nub doesn't read.

[[vendor/aube/crates/aube-lockfile/src/pnpm/project_fields.rs]] handles `publishConfig.directory`. A link to such a project leads to that directory, and pnpm 10, 11 and 12 record it as `publishDirectory`. pnpm 11 and 12 also record `linkDirectory: false`, which turns it off. No other package manager goes by the directory, and neither does Nub in a project of its own. So a switch to pnpm or from it moves these links, and leaves in the lockfile the project fields that the next package manager writes ([[vendor/aube/crates/aube-lockfile/src/pnpm/project_fields.rs#LockfileGraph#adapt_projects]]).

The directory is a build's output as a rule, so the first install often links one that isn't there. Its `package.json` names its commands. pnpm 10 links them on the first install after the build, pnpm 11 also before it from the project's own `package.json`, and pnpm 12 not at all. Nub does what pnpm 11 does. It links them again when a script of the install makes the directory, and on the next install when something else did.

## Projects npm, Bun and Yarn manage

A lockfile that npm, Bun or Yarn wrote says where its packages go, so none of pnpm's rules apply to its peers. A resolve with no lockfile binds them as that package manager does.

[[vendor/aube/crates/aube-resolver/src/peer_context.rs#resolve_lockfile_peers]] binds the peers of all three formats under `Placed`, for an install, an import and a conversion alike. The formats record different amounts:

| Lockfile | A required peer | An optional peer |
| --- | --- | --- |
| npm | The copy the package sees from where it is placed | The same |
| Bun | The copy the package sees | The same, for a copy nothing else in the lockfile leads to |
| Yarn 1, Yarn 2 and later | Nothing | Nothing |

Bun before 1.4 kept an optional peer when the dependency that brought it went away, for as long as a package could use it. Bun 1.4 and 1.5 drop it at that moment, but keep such an entry where a lockfile already has one. Of 944 `bun.lock` files in public repositories, 75 do, `jiti` and `rollup` most often. Without an edge an install leaves such a package out, and the next write drops its entry. The same goes for a project's own optional peer: Bun 1.3 and 1.5 install one the lockfile holds, and keep it through an `add`, at the locked version whatever range the project has for it. One that only `peerDependenciesMeta` names counts too, and one that doesn't run on the machine is left out. So its entry counts as an optional dependency of the project that declares the peer. Of the others only pnpm installs a project's optional peer, and only one with a range, so a conversion to any other lockfile leaves it out.

Such a peer can come from a folder, an archive, a repository, or a URL as well. In Bun 1.3.14 the root's stays through an `add`, while a member's goes once the member's own dependencies change. Bun 1.5.0 kept an archive in both. No manifest names that archive any more, and the two read its path from different places: Bun 1.3.14 from the folder of the member that has the peer, and Bun 1.5.0 from the root. Nub's reader looks in the root and then in the member's folder, and a resolve leaves a member's archive out, because no spelling suits both.

The tools disagree most when the root has a version out of range. With `react` 17 in the root and a member whose package peers on `react` 18, where the graph also holds 18, that package loads:

| Package manager | A required peer | An optional peer |
| --- | --- | --- |
| npm 11 and 12 | 18, nested in the member | 18 |
| Bun 1.5, both linkers | 17 | 17 |
| Yarn 1.22, Yarn 4.19 with `node-modules` | 17 | 17 |
| pnpm 10 and 11 | 17 | 18 |

pnpm's rule for optional peers would therefore move them in a project Bun or Yarn installed, on a frozen install as well, and its rule for required ones would break npm's nesting in a fresh resolve.

### A peer on the name of a workspace's project

Bun counts the projects of a workspace among what its root has. A peer with the name of one takes that project at any version, ahead of a registry version in range, whether a project or an installed package has the peer and whether it is optional.

Measured with `react` as a project at 17.0.0, beside a project that depends on `react-dom` 18.2.0, whose peer is `react` `^18.2.0`:

| Who else depends on `react` | `react-dom` loads |
| --- | --- |
| Nobody | The project |
| Another project, on `^18.0.0` | The project |
| The same project, on `^18.0.0` | 18.3.1 |
| The root, on 16.0.0 | 16.0.0 |

- A dependency goes by its range as ever. Only a peer takes a project it doesn't accept. In range, Bun links the project for what an installed package depends on as well.
- Bun does compare a `workspace:` range, and stops the install when the project is out of it.
- A peer on the root project's name gets the registry's package. If a member has that name too, it gets the member, and a project can link the root with `workspace:`.
- `linkWorkspacePackages = false` in `bunfig.toml` keeps a dependency on a plain range from linking a project. It has no say over a peer or a `workspace:` range. With a `bun.lock` that has the link, Bun 1.5.0 keeps it, and Bun 1.2.23 and 1.4.0 resolve again.

Bun 1.4.0 and 1.5.0 agree on all of this. Bun 1.1.45 and 1.2.23 give a peer the project too, in the third row as well. Bun 1.3.5 links nothing for such a peer in a new workspace.

`bun_peer_range` on [[vendor/aube/crates/aube-manifest/src/lib.rs#PackageJson]] is the rule. The resolver asks it for the peers of projects and packages, and [[vendor/aube/crates/aube-workspace/src/graph.rs#ProjectGraph]] for the order that projects run in, so that a project's edge leads where its link does. A `bun.lock` has no row for an optional peer, so its reader links one that leads to a project.

### Which version a peer brings about in npm

In npm a peer has a say in the version of what it names. Where a package finds a copy out of its peer's range, npm takes the newest version in that range, and everything else that accepts it gets that one too.

npm 11.21.3 and 12.2.3 agree on all of these. `host` is there from 1.0 to 1.4 and as 2.0, and `plugin` has the peer `host` `<1.2`.

| The project has | Installed |
| --- | --- |
| `plugin`, and `host` on `^1.0.0`, `*`, or `latest` | `host` 1.1 |
| `host` on `^1.0.0`, and a package that depends on `plugin` | `host` 1.1 |
| `host` on `^1.3.0`, and a package that depends on `plugin` | `host` 1.4, and `host` 1.1 with `plugin` below that package |
| A package that depends on `plugin` and on `host` `^1.3.0` | `host` 1.1 with `plugin` at the root, and `host` 1.4 below that package |
| The same, and `host` on `^1.3.0` | `host` 1.4, and `plugin` at the root finds that one |
| `host` on `^1.0.0` in one workspace project, `plugin` in another | `host` 1.1 for both |
| `plugin`, and `host` on `^1.3.0` | Nothing: npm stops with `ERESOLVE` |

An optional peer counts like a required one. npm tries the newest version in the range of one peer at a time, so with a second plugin that takes 1.2 and 1.3 it stops, and with one that takes up to 1.2 it finds 1.1.

A package that depends on both keeps its own version, so `plugin` can't have another one below it. npm puts `plugin` at the root and its peer beside it. Only a `host` that the root project has itself stands in the way. npm then leaves `plugin` with that version, without an error, even if the project's range takes 1.1 as well. A `host` that a workspace project has doesn't matter here. With two such plugins that exclude each other, the first by name goes to the root, and the other one stays with the package.

pnpm, Yarn, and Bun leave the package with what is beside it.

[[vendor/aube/crates/aube-resolver/src/resolve/driver/npm_peers.rs]] does it once every dependency is in place, before missing peers are added. It looks up what the nearest package or project above leads to, moves the dependencies that accept the new version, and gives a package a copy of its own where one of them doesn't. [[vendor/aube/crates/aube-lockfile/src/npm/place.rs]] then finds the place for it in `package-lock.json`. Where npm stops, the project keeps the version it asks for. A peer that only the compatibility database adds has no say, since npm doesn't know it.

A locked version stays as long as every peer takes it. An update goes to the newest one that they all take, also for a package that only other packages need. `nub update host@latest` and `nub update --latest host` take the newest release, as `add` does. A version or a tag for a package that only others need counts too. npm's own `update` takes only names. A lockfile can also have a version already that a peer refuses. npm looks at that only for packages that the root leads to. A link to a workspace project leads nowhere in npm's tree, so what only a project has stays as it is until an update moves it, and `npm ci` takes such a lockfile. Where npm does look, the version moves if everything accepts the new one. If not, the new one goes to the root, and the other one moves down to what needs it. That's not possible if the root project has the package itself, or if another package's peer holds the version at the root. A package can only go further down with its peer if the root project doesn't ask for it, and if what brings it doesn't share a peer with it: those two have to find that peer in one place.

npm resolves with what a command asks for, and saves a range for the version that comes out. So `npm install host plugin` installs `host` 1.1 and saves `^1.1.0`. A name takes any version, or any in the range that the project has for it, and a range takes any in it. An exact version stays, and so does what a tag stands for. If the project has `plugin` already, `npm install host` can still take 2.0, and `npm ci` refuses the lockfile that comes out. If only another package brings `plugin`, npm takes 1.1. Nub takes 1.1 in both cases, the newest that `plugin` accepts, even if an older one is locked. Only a `plugin` that a workspace project asks for itself goes along when the root gets 2.0, in Nub too, and `npm ci` takes that lockfile. Nub picks a version and saves its range before it resolves, and [[vendor/aube/crates/aube/src/commands/add/settled.rs#save_settled_ranges]] corrects that range if another version comes out.

The project can have the package in `peerDependencies` too, for its own dependents. npm changes that range with `--save-peer`, or if no other section has the package. Beside a dev dependency it also does if the new range has nothing in common with the old one, but not with `--save-dev`. It decides once the version is known, so in Nub both saves go by that rule.

npm leaves such a peer as it is if only a package brings the one that has it. If a project asks for that one, npm stops and writes nothing, not even what it could put right. npm goes by name, so what has moved before its turn no longer counts: `vitest` 4.1.12 and `@vitest/coverage-v8` 4.1.9 refuse each other, but the plugin comes first and moves `vitest`. With a plugin that comes after its package, npm stops. So Nub leaves every version that a peer refuses in the lockfile then, and still installs. It does the same without a network, since the versions in the lockfile may be the only ones at hand. `nub dedupe` resolves without the lockfile and puts right whatever can be.

### npm's `legacy-peer-deps`

With this setting npm builds no peer edges at all, for a package or a project. It installs no peer, reports no conflict, and places every package as if nothing declared one.

A package then loads what its place in npm's tree leads to, in any version. That can be a copy an unrelated package brought. Where `plugin` peers on `host` 1, npm 11 and 12 agree on all of these:

| The project has | npm's tree holds | `plugin` loads |
| --- | --- | --- |
| `plugin` | No `host` | None |
| `plugin` and `host` 2 | `host` 2 at the root | 2 |
| `plugin`, and a package that depends on `host` 2 | The same | 2 |

So under [[vendor/aube/crates/aube-util/src/engine_context.rs#EngineContext]]'s `legacy_peer_deps` a graph has no peer edges, whether an install resolved it or read it from `package-lock.json`. npm's placement and the lockfile follow from that. The isolated layout gets its links in the last step before linking: [[vendor/aube/crates/aube-lockfile/src/npm/linked_peers.rs#link_peers]] looks each peer up from the places the package has in npm's tree. npm's own `install-strategy=linked` does the same under this setting. When two places of one version find different copies, each gets an entry of its own.

npm marks an entry with `peer: true` when only a peer leads to it, and writes no such mark under the setting. A lockfile with one was therefore made without the setting, and an install that has it on resolves again. In the other direction the file says nothing, so the install state records whether the last install had the setting on.

## A project's own peers

What a project itself has in `peerDependencies`, and in no other section, is installed by some package managers and not by others.

| Package manager | A required peer | An optional peer |
| --- | --- | --- |
| pnpm 10, 11 and 12 | Installed | Installed, if it has a range |
| npm 11, Bun 1.3 and 1.5 | Installed | Left out |
| Yarn 1.22 and 4.19 | Left out | Left out |

Without a peer that they install, pnpm's frozen install and `npm ci` refuse a lockfile, and Bun's frozen install leaves the peer out. pnpm refuses one outside the range as well. So a conversion resolves the peers that the new package manager installs and the lockfile lacks, and with them an optional one from a `bun.lock` that the range has moved away from. [[vendor/aube/crates/aube/src/commands/install/folders.rs#resolve_folders_and_peers]] does it against the locked versions, and nothing else moves. If a peer can't be resolved, the conversion warns and goes on without it.

## A repair pnpm does not know about

An optional peer from Nub's compatibility database repairs an undeclared import, and pnpm has no such entry. So it adds no copy that pnpm would not install, and no lockfile holds it.

Applied as a peer it would split packages: two members on `typescript` 5.8.3 and 5.9.3 would get two copies of `@typescript-eslint/types`, and neither hoisting nor collapsing helps, because the versions genuinely differ. So these entries are no part of a resolve. [[vendor/aube/crates/aube-resolver/src/peer_context/database.rs#DatabasePeers]] adds them to the graph an install is about to link, as an optional edge that no one writes down. The package keeps one identity, and the target is a sibling exactly where a peer would have made it one.

Every install takes this step, on a graph it resolved and on one from a lockfile, whichever package manager wrote that. `loglevel-plugin-prefix` finds `loglevel` after a frozen install from a `package-lock.json` as it does after a fresh one. The database belongs to the running Nub and not to the project, so the install state holds its hash: a Nub with other entries links again.

The target is what the paths to the package provide, and the highest version of those. Binding from the path rather than from anywhere in the graph is deliberate. An edge to a target that only sits on a cousin's path stops the package's phantom eject, which takes the target's `@types` package out of reach: `gradient-string` importing `tinycolor2` goes from resolved to TS7016. A package that has the repaired one as a peer is not on the path either: a peer comes from above its consumer, and what the consumer depends on is below it. Where nothing on the way from a project to that consumer has the repaired package, it was installed for the project and finds what the project has, or else what the packages between the two have. That holds for each project by itself, so another one that depends on the repaired package directly takes nothing away.

The step comes after the peer pass. In the pass the edge would be a path pnpm does not have: `nx` holds `supports-color` 7 and has an entry for `@nx/js`, so `debug` under `@nx/js` would bind 7 while every other `debug` binds the 8 the hoist chose. It also comes after the platform and `--prod` filters, since an edge would revive what they drop, such as `@img/sharp-wasm32` under `next`. An install takes these steps once for the entries it writes while the downloads run and once for the links it makes at the end, in the one function [[vendor/aube/crates/aube/src/commands/install/mod.rs#filter_graph_for_install]]. An entry of the shared store is named after a hash of what its package links to, so a second order would put a link under a name that stands for none. A hoisted tree gets no edges: there the import finds what npm's layout gives it.

Older Nubs wrote the edge into the lockfile, and a lockfile cannot say whether an optional edge is this repair or a dependency the package declares, since both are written the same way. When an entry names the edge's target, the edge stays while the target stays in the graph. Otherwise the package's manifest decides, and an edge it does not declare goes.

An edge like this moves without changing the package's key, so a store directory an earlier install left is not current just because it exists. The linker brings its dependency links in line with the graph when it reuses the directory.

### A repair that requires a peer

The databases of pnpm and Yarn also name required peers, such as `react` for `reactcss`. Nub installs those in every project, npm's and Bun's included, so they are in the lockfile. npm and Bun have no such database.

Their lockfiles record a package as its manifest declares it, and no entry would ask for `react` then. `npm install` takes such an entry out, and Bun 1.3's frozen install refuses the lockfile. So a package lists a repair's peer where the copy is there for nothing else ([[vendor/aube/crates/aube-lockfile/src/bun/write.rs#repairs_alone]], and `Placement::repairs_alone` for npm). In a project that has `react` anyway, the package is recorded as npm and Bun do it themselves.

There's an exception for npm. `react-draggable` gets `react-dom` this way, in the newest version, and that can want another `react` than the project has. If the root of the project depends on `react-draggable`, `npm ci` stops at such a peer (`ERESOLVE`), unless no entry asks for the package that has it. So the peer isn't listed then, and `npm ci` takes the lockfile.

Bun 1.3 reads one entry of a package and takes it for all of them. So in `bun.lock` each of them lists the peer, though only one copy of the package may need it.

## Changelog

Revision history.

- 2026-11-05 — Initial publication.
- 2026-12-22 — Added what a resolve from an existing lockfile does with the peers it records, the rules by package manager, and what npm, Bun and Yarn load.
- 2026-12-22 — Added what happens to a name that is a package's own dependency and its peer.
- 2026-12-22 — Added injected projects, and links to the directory a project is published from.
- 2026-12-22 — Added the optional peers that only a `bun.lock` leads to.
- 2026-12-23 — Added that pnpm never links an injected project that is published from another directory.
- 2026-12-22 — Added the split of a package that only passes a peer on, and the order of naming and merging.
- 2026-12-22 — Added when a package's own dependency provides its peer, when a required peer counts as missing, and copies on a peer cycle.
- 2026-12-22 — Added the commands of a published directory that is built after it was linked.
- 2026-12-23 — Added when an injected copy is filled again.
- 2026-12-23 — Added what stands for a key that two different copies share.
- 2026-12-23 — Added a project's own optional peer that only a `bun.lock` leads to.
- 2026-12-23 — Added when a peer takes the place of a package's own dependency, by package manager and release. The page had said that the project's version always wins, and that pnpm 11 and 10 differ only on a relock.
- 2026-12-23 — Added what a pnpm lockfile lists for a peer that an override reaches.
- 2026-12-23 — Added when a package behind an alias is a candidate for a missing peer.
- 2026-12-23 — Added what happens to a peer in the lockfile when what provided it goes.
- 2026-12-23 — Added which version and which optional peers Bun keeps, and what a conversion does with them.
- 2026-12-23 — The compatibility database's edges are added to the tree of every install and to no lockfile. The page had them added to the resolved graph, and so written into the lockfile.
- 2026-12-23 — Added how a copy of an injected project is resolved, and when it becomes a link.
- 2026-12-23 — Added that a package doesn't provide the database's peers to a package that it has as a peer itself.
- 2026-12-23 — Added a provider that is a project of the workspace, and a package that is reached another way than in the lockfile.
- 2026-12-23 — Added where a peer that only a `bun.lock` leads to can come from, and where Bun looks for an archive.
- 2026-12-23 — Added which of its own peers a project gets from each package manager, and that a conversion adds them.
- 2026-12-24 — Added what a peer on the name of a project takes in a Bun workspace.
- 2026-12-24 — Added npm's `legacy-peer-deps`.
- 2026-12-24 — Added what a project gets for a peer that the workspace's root has from a path.
- 2026-12-24 — Added what `linkWorkspacePackages = false` does to a `bun.lock` that has the link.
- 2026-12-24 — Added what a switch does with the directory that a project is published from.
- 2026-12-23 — Added the releases that check a hoisted version's own peers. The page had every pnpm 11 count the lockfile's versions second.
- 2026-12-24 — Added that a peer gets its version in the round that first misses it.
- 2026-12-24 — Added what `package-lock.json` and `bun.lock` list for a peer that a repair requires.
- 2026-12-25 — Added that a version installed for a peer of the root isn't one that the root asks for.
- 2026-12-25 — Added that Bun links a project for what an installed package depends on.
- 2026-12-25 — Added what happens to a copy that only an optional peer leads to.
- 2026-12-25 — Added which version a peer brings about in npm.
- 2026-12-25 — Added what a tag in an update stands for.
- 2026-12-25 — Added when npm changes the project's own peer range.
- 2026-12-26 — Added that a repaired package which was installed as a peer finds what the project has, whichever other projects depend on it.
- 2026-12-26 — Added what a hoisted peer brings about: which ranges count in the next round, where it finds its own peers, and that every project sees what the root got.
