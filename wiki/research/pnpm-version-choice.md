# Which version a range takes under pnpm

A range usually admits several versions. pnpm weighs its reasons to prefer one of them, and takes the highest only where it has none. What counts as a reason, and how much, differs between the releases of pnpm 9 to 12.

Measured with small fixtures on pnpm 9.15, 10.34, and more than twenty releases of 11 and 12 up to 12.30, and compared with their sources: fresh installs, installs and `pnpm dedupe` over a lockfile, one project and several. In the examples `x` has the versions 1.0.0, 1.1.0, and 1.2.0, and `wants` depends on `x@^1.0.0`.

## The reasons

pnpm adds up a weight for each version. The heaviest one that the range admits wins. Among equals it is the one tagged `latest`, then the highest. From 11.28.0 and 12.6.0 on, a deprecated one comes after the others, also if it is tagged `latest`.

| Reason | 9 and 10 | 11.0 to 11.28.6, 12.0 to 12.14 | From 11.28.7 and 12.15 |
| --- | --- | --- | --- |
| A project's manifest names it or a range with it, or the project's own dependency got it | 1,000 | 1,000 | 1,000,000 |
| A package above the dependency has it as a sibling | 1 | 1 | 1,000 |
| The lockfile has it | 1 | 1,000,000 | 1 |

- A specifier that is the same as the range itself says nothing, and neither does one that names another place, such as `workspace:*` or `npm:other@1`.
- A manifest counts as the overrides leave it. Under the override `x: ^1.0.0`, a project that asks for `x@1.0.0` names the range and not the version.
- `pnpm dedupe` lowers the lockfile's weight to 1 in 11.27.1 to 11.28.6 as well.
- Up to 11.27 and 12.6, a version that has one reason gets nothing for the next one, except that the lockfile's weight is added to that of an exact specifier. Later releases add them up. pnpm 12 counts a version once if it is on several levels of the path.
- A `catalog:` specifier counts for what it stands for from 11.28.0 and 12.7.0 on, and for nothing before.
- The manifests of all projects count. From 12.16.0 on an install takes only the project's own, while `dedupe` still takes all. What a project has only as a peer is the exception: there every manifest counts, in an install too.
- With `resolutionMode: lowest-direct` a project's own dependency takes the lowest of the heaviest versions. Everything below it goes by the highest.

## What is no reason

A version that was chosen somewhere else in the tree is none. Only the way to the dependency counts: what its project got, and what the siblings of each package above it got.

| Fresh install | `wants` gets |
| --- | --- |
| Beside a package that depends on `x@1.0.0` | 1.2.0 |
| In a project that has `x@1.0.0` | 1.0.0 |
| Below a package that has `x@1.0.0` | 1.0.0 |
| Below one that has `x@1.1.0`, in a project that has `x@1.0.0` | 1.0.0 |
| Below a package that has `x@1.0.0`, and also as the project's own dependency | 1.2.0 |

npm, Yarn, and Bun differ here. Their ranges share a version that is already in the tree.

## A package that is reached twice

A package resolves its dependencies once, so one of the ways to it decides, as in the last row above. Which one differs between pnpm 11 and 12.

- pnpm 9 to 11 take the shortest way. All projects are resolved together, level by level.
- pnpm 12 finishes one project before the next, in the order of their paths. The first project that reaches the package decides, even if a later one depends on it directly. With a lockfile, a later one can decide too ([[pnpm-version-choice#Over a lockfile#Subtrees that pnpm 12 takes whole]]).

## Over a lockfile

What a locked package's dependencies take depends on how the package is reached now. A dependency only keeps its version where the package is in its old place.

| The package is reached | 9 and 10 | 11.0 to 11.27 | From 11.28 | 12 |
| --- | --- | --- | --- | --- |
| Where the lockfile has it | Keeps them | Keeps them | Keeps them | Keeps them |
| In the place of another version of it | Keeps what that version had | Keeps what that version had | Keeps what that version had | Weighs them |
| By a new way, with the package in the lockfile | Weighs them | Weighs them | Keeps them | Mostly weighs them, see below |
| For the first time | Weighs them | Weighs them | Weighs them | Weighs them |

A dependency that is kept can still follow the projects:

- pnpm 9 to 11 weigh it again if a project's own dependency on the same package is new, or has another version or specifier than before. For the dependencies of a package that a project depends on directly, only that project and those before it count.
- From 11.8 on it goes up to a version that the lockfile doesn't have yet, if a manifest names that one or the project got it. From 11.28 on it goes up to what its project has, whether that is new or not, and to a new version of another manifest only where the project has none.
- pnpm 12 only takes it up: to what its project has, whether that is new or not, unless the package is taken whole, as described next. Up to 12.14 nothing goes up below a package that is taken whole either. From 12.15 on the change of another project counts too, where the project itself doesn't depend on the package.

| `x` in the project, `wants` locked | 9 and 10 | 11.0 to 11.7 | 11.8 to 11.28.6 | From 11.28.7 | 12 |
| --- | --- | --- | --- | --- | --- |
| Goes from 1.0.0 to 1.1.0 | 1.1.0 | 1.0.0 | 1.1.0 | 1.1.0 | 1.1.0 |
| Goes from 1.1.0 to 1.0.0 | 1.0.0 | 1.1.0 | 1.1.0 | 1.0.0 | 1.1.0 |
| Goes away | Stays | Stays | Stays | Stays | Stays |

### Subtrees that pnpm 12 takes whole

pnpm 12 takes a package that is in its old place together with everything below it, before it settles the other packages of that level. What is in there keeps its dependencies, even where a new way leads to it first.

- A package that depends directly on something a project changed isn't taken whole. The packages below it still can be, one level further down.
- Folders and copies of injected projects are never taken whole, and neither is a package that has one below it. From 12.16.1 on the same goes for a package that declares a peer dependency.

Between two projects, the one where a package is higher up decides about it, and else the first one. That goes for every package, whole or not. So where the first project comes to have a package by a new way, its dependencies keep their versions if a later project has it higher up, in its old place. If they go up to a project's own version, it is that project's.

Two projects can have shared a copy of the package before. Then the first one decides, wherever it has it.

A project's own dependency also stays in its place under another specifier, as long as that admits the locked version. In pnpm 9 to 11 the place is lost with the specifier.

`pnpm dedupe` keeps none of these edges and weighs every dependency again. In 12.0 to 12.6 it also takes the dependencies of a locked package up to the project's version, whatever weighs more.

## Changes that the lockfile already answers

pnpm doesn't resolve for every change. From 11.22 on, and in every 12, it first tries to write the change into the lockfile. If that works, nothing else moves, whatever the weights say.

The result has to pass the check that `pnpm install --frozen-lockfile` makes. `install`, `add` with a version or range, and `remove` all do this.

| Change | Up to 11.21 | From 11.22 and in 12 |
| --- | --- | --- |
| A dependency goes to a version or range that the lockfile has a version for | Resolves | Takes the highest of those |
| A dependency goes, or moves between `dependencies` and `devDependencies` | Resolves | Edits |
| A project goes, or a new one asks for what the lockfile has | Resolves | Edits |
| An optional dependency is ignored now | Resolves | Edits |
| A catalog's range changes, and the locked version still fits | Resolves | Edits; in 12 only if nothing else changed |
| A dependency goes that a peer needs | Resolves | Resolves |
| A version that the lockfile doesn't have, a tag, or an `npm:` alias | Resolves | Resolves |
| A project with peers of its own that it doesn't install itself | Resolves | Resolves |

- From 11.28.7 and 12.15 on, a new dependency that some package has as a peer needs a resolve.
- From 11.28.12 and 12.20 on, so does a new one that has a peer, or something with a peer below it. A dependency that goes counts with everything that only it brought: if a peer had any of that, pnpm resolves.
- Up to 12.26, pnpm 12 resolves for every change while an override applies to a project's own dependency. Up to 12.22 it does so if a new project has no dependencies.
- `--no-frozen-lockfile` doesn't resolve while the lockfile is current, in pnpm 10 either. `--force` is the same, and with a change it resolves in 11 and edits in 12. `--prefer-frozen-lockfile=false` and `--fix-lockfile` always resolve.

So an edit can leave a dependency below a version that a resolve would take it up to. The next resolve does that from 11.28 on, for any reason. In 12 it does so for a package that isn't taken whole.

## Overrides, catalogs, and hooks

An override stands for the range of each dependency it applies to. The lockfile's version stays while it fits that, and the version is weighed like any other where it doesn't.

| Change | A locked dependency |
| --- | --- |
| An override comes, or has another value, and the locked version fits it | Stays in 9 to 11. pnpm 12 first moves it to the highest version of the lockfile that the override admits |
| An override goes that applied to every dependency of that name | Stays up to 11.27 and 12.6. Later releases choose as if the lockfile had no version of the package. pnpm 11 still offers those versions to a missing peer, and 12 doesn't |
| An override goes that names a parent or a range | Stays |
| `packageExtensions` or the pnpmfile changes | Stays. pnpm only reads each manifest again |

pnpm 12 takes no subtree whole after such a change of a hook or an extension, nor after an override goes, nor when a catalog moves to a version that other packages have too. Each locked dependency then goes up to the project's own version, even if that didn't change.

### The version that a catalog's entry has

The lockfile records which version an entry of a catalog stands for. A project that starts to use the entry takes that one in most releases, even if the lockfile has a higher one in range.

| Releases | An install | `pnpm dedupe` |
| --- | --- | --- |
| Up to 10.13 | A project that starts to use the entry takes the recorded version | Goes by the record too |
| 10.14 to 11.17 | The same | Weighs the entry like any range |
| 11.18 to 11.21 | The same | Goes by the record |
| 11.22 and later 11 | The same, and so does a project that the lockfile has at another version | Goes by the record |
| 12.0 to 12.28 | Weighs the entry like any range | Weighs the entry like any range |
| From 12.29 on | Every project that uses the entry takes the recorded version | Weighs the entry like any range |

- The record counts while the entry's range is the same as before. From 12.29 on, it also counts under another range that still admits the version. An update passes over it.
- Under an entry that is an alias, pnpm 11 leaves a project where it is, and pnpm 12 weighs the entry.

## Optional peers that only the lockfile has

An optional peer that nothing on its path provides takes a version from elsewhere in the tree. Whether a version that only the lockfile still has counts there depends on the release.

| Releases | A version that only the lockfile has |
| --- | --- |
| 9, 10, 11.5.1 to 11.28.6, 12.0 to 12.8 | Counts like the others. The highest in range wins |
| 11.28.7 and later 11, 12.9 to 12.24 | Counts if no version of the tree is in range |
| 11.0 to 11.5.0, from 12.25 on | Doesn't count |

So after `x` leaves a project, a package with the optional peer `x` keeps it in the lockfile under most releases, and drops it under the last group.

The version of a workspace project counts as one of the tree's in every release while another project links it. A repository that develops `x` 1.0.0 itself keeps the registry's `x` 1.0.0 for a tool it uses.

With `auto-install-peers` off, pnpm 9 to 11 drop it. pnpm 12 goes by the table there as well, and up to 12.20 also for a required peer.

Where the recorded version is still in the tree and a package brings a higher one, the peer stays from 11.5.2 on. A `pnpm dedupe` moves it up in every pnpm 11, and leaves it in 12. Older releases move it in an install, too. The next two sections have the reasons.

### Projects on different versions of a peer

A lockfile has a copy of a package for each version of a peer, so two projects can be on two versions of the same optional peer. Later releases ask what the project had before they look at the rest of the tree.

| Releases | A missing optional peer takes |
| --- | --- |
| 9, 10, 11.0 to 11.28.6 | The highest in range |
| 11.28.7 and later 11, 12.9 to 12.24 | What the project had and the tree still has, else the highest of the tree, else what the project had |
| 12.0 to 12.8 | What the project had |
| From 12.25 on | What the project had and the tree still has, else the highest of the tree |

What a project had is in the keys of its own dependencies in the lockfile, in which pnpm names every peer of the package and of what is below it. A dependency counts there while its specifier is the same. pnpm 12 counts all that the lockfile has up to 12.20, and in an install from 12.21 on every one that is still the same package.

## Peers that stay with their package

What pnpm hoists for a missing peer is one version for the whole project. A package that is where the lockfile has it can go on with another one, the version that it had there.

| Releases | An install, while something else keeps the recorded version in the tree |
| --- | --- |
| 9, 10, 11.0 to 11.5.1, 12.0 to 12.20 | Gives the package what is hoisted |
| 11.5.2 to 11.28.11 | Leaves it at the recorded version, unless that one has peers bound for it |
| 11.28.12 and later 11, from 12.21 on | Leaves it if the recorded version has no dependencies and no peers |

It is the same for optional and required peers. So a project can have one peer at two versions: for a package that was there first, and for one that came along with the second version. The next install leaves both as they are.

A `pnpm dedupe` gives every package what is hoisted. So does an install where the workspace root's range excludes the recorded version.

## Required peers that nothing provides

Each project picks a version for a required peer that nothing on its path provides: the highest in range that the tree has, or else a new one. The range is the one that all of the project's packages agree on (`mergePkgsDeps`).

A version counts for its package, whatever name it is installed under. If anything in the workspace has `"old": "npm:leaf@1.2.0"`, a missing peer `leaf` gets 1.2.0 as well, and pnpm installs that under its own name too. Optional peers follow the same rule. Every release does this.

An override for the peer's name alone comes first from 11.18 on. pnpm installs what it says, such as another package or a tag, and looks neither at the tree nor at the ranges. One for a single parent only changes the range that this package asks for.

Say one project needs `^1.0.0`, a later one `>=1.0.0`, and 1.2.0 and 2.0.0 are out:

- Up to pnpm 11, no project sees what another one picks, so they get 1.2.0 and 2.0.0.
- pnpm 12 looks at one project after another, by path, and what one gets is in the tree for the next. Both get 1.2.0. With the ranges the other way round, they get 2.0.0 and 1.2.0 there too.

What is installed for a missing peer can miss peers itself. pnpm 12 settles those before it looks at the next project. pnpm 11 settles them after the first ones of every project. If the first project gets a package that needs `>=1.0.0` this way, and the second project needs `^1.0.0` itself, pnpm 12 gives them 2.0.0 and 1.2.0, and pnpm 11 gives both 1.2.0.

A package can come to a project where the lockfile already has the peer for another one, but out of the new one's range. Since 11.14 the project then picks one version for both, so 2.0.0 gives way to 1.2.0 when a package comes that needs `^1.0.0`. The first package only stays where it is if something depends on 2.0.0 itself, as in the table above (`pinLockedPeerProviders`).

Since 12.10, each project picks again in every resolve. If the lockfile has 2.0.0 for a project and an earlier one comes to need `^1.0.0`, both have 1.2.0 after that.

Where a package doesn't keep the version it had, the releases differ in what they choose from:

| Releases | The highest of |
| --- | --- |
| 9, 10, 11.0 to 11.28.4, 12.0 to 12.9 | The tree and the lockfile |
| 11.28.5 and later 11, from 12.10 on | The tree, or the lockfile if the tree has none in range |

An `update` goes by the project here, for no manifest names the peer. One that names it leaves out what the lockfile has, from 11.28 on and in every 12. One that names nothing does so in pnpm 12 alone, whatever its `--depth`.

From 11.28.12 and 12.21 on, the version that the lockfile has for the project itself comes before the highest one that it has (`getRequiredPeerTiers`). Say two projects depend on 1.2.0 and 2.0.0, a package in each needs the peer, and both projects drop their own dependency:

- In pnpm 11, one keeps 1.2.0 and the other 2.0.0. A dedupe moves both to 2.0.0.
- In pnpm 12, the first one decides. If it had 1.2.0, both have that now, also after a dedupe.

If the workspace root depends on the peer, that decides instead: the project that misses the peer installs it as if it asked for the root's range itself (`workspaceRootDeps` in `hoistPeers`). The project's own reasons pick the version then, and not the root's. With `^1.0.0` in the root, locked at 1.0.0, and 1.1.0 in another project, the peer gets 1.1.0. Every release leaves it there when 1.2.0 comes, or when the other project drops 1.1.0.

Once both 1.1.0 and 1.2.0 are there, a second package that misses the peer makes the project choose again, and the higher one wins. From 12.30 on the choice stays at 1.1.0 while every package of the project that has the peer in the lockfile has it at that version (`locked_peer_binding_key`). A dedupe chooses again in every release.

Up to pnpm 11, optional peers narrow a required one. If some packages of a project need a peer and others have it as an optional one, the version has to be in the range of them all. With `>=1.0.0` needed and `^1.0.0` optional, that is the highest 1.x even where 2.0.0 is out. pnpm 12 goes by the packages that need the peer.

- Each project does it with what its own packages miss, so the next one can have 2.0.0.
- It takes the packages together that miss the peer in the same round. One that only comes with another missing peer is too late. So is a version of the peer: `recharts` needs `react-is`, and `@testing-library/dom`, itself a missing peer, brings an old one. That isn't there yet when `recharts` gets its own.
- Since 11.14 a version of the tree or the lockfile counts only if it is in the range of them all. Before that the narrower range is for a new version, and one that is there for those that need it wins. pnpm 10 then gives every project the highest one in the lockfile at the next change.
- Where the ranges leave nothing in common, the packages that need the peer decide since 11.28. Older releases install nothing.

The peers of a package that is only there as an optional peer are settled after the optional ones. They share what the project got for those, and take the highest version of the tree otherwise.

## How Nub follows it

[[vendor/aube/crates/aube-util/src/version_weights.rs#VersionWeights]] is this page as data, by the release that the project declares, or the newest one without a declaration. An install uses it in pnpm projects, `nub dedupe` for `nub.lock` too.

- The resolver asks for each range before it looks for a version that is already settled. It remembers the first package that led to each one, and what the lockfile has in that place.
- What the resolve and the lockfile have at hand mostly settles it. Metadata is read only if a manifest's range could prefer a version that nothing has yet, or if two versions at hand weigh the same, so adding a package whose dependencies are all locked asks the registry for that package alone.
- Cached metadata can lack a version. It only confirms the one that is ahead, and the registry decides everything else.
- pnpm reads the manifest of every locked package that it reaches by a new way. Nub does so only if some reason speaks for another version than the locked one, since that one is sure to win otherwise.
- A resolve has one copy of each package for the whole workspace until its peers are bound. `RecordedPeers` therefore reads from the lockfile what each project had, and `LockedPlaces` which packages pnpm 12 takes whole.
- The peer pass follows the lockfile from each project down, so it knows what every package had in its place. pnpm 11.8 to 11.29 lose that place for a provider without dependencies when they hoist the same version again, and move the peer then. Nub leaves it.
- The resolver picks the required peers that the workspace root asks for too (`pick_root_peers`), since the peer pass knows no reasons. The pass then finds each at its project, as if that depended on it. The same goes for every other required peer: each project that misses it gets a pick of its own, or it would take another project's. An override for the name alone leaves nothing to pick.
- pnpm's rounds are distances here: how many missing peers lie on the way from the project to the package. So a lockfile needs no replay. For pnpm 12, one project is finished after the other (`finish_projects`). Before that, all projects are looked at in the same state, round by round (`open_project_peers`). A version that only comes with a missing peer of the same round or a later one is left out of the choice (`come_later`).
- What the resolver has settled is listed by the name it is installed under. The versions of a package under other names come from the list that the weights use for the same question (`aliased_versions`).
- Where the ranges have nothing in common, or no version that is published, Nub goes by the packages that need the peer in every release. pnpm 10 and 11 stop with an error in the second case.
- In a pnpm project, `LockfileGraph::edited` proposes the lockfile with the change written into it, and an install goes on with it if it passes the check of a frozen install. A change that it doesn't know, such as a setting, leads to a resolve.
- After a change of the extensions or hooks, the resolver reads each manifest again at the locked version.
- A project of Nub's own takes the recorded version of a catalog's entry when it starts to use it. Without a change in a manifest, Nub leaves a project that has another one, where pnpm 11.22 and later resolve again.
- A chosen version stands in for the range until the release age limit or the trust policy refuses it. The range then takes another version, as in `pnpm dedupe`, which doesn't weigh a version that is too new.
- Projects of other package managers, and Nub's own, share a version of the tree instead.

## Changelog

Revision history.

- 2026-12-23 — Initial publication.
- 2026-12-25 — Added which of two versions with the same weight comes first in each release.
- 2026-12-25 — Corrected what pnpm 12 does without `auto-install-peers`, where all releases but the first ones were said to drop the peer.
- 2026-12-25 — Added what the recorded version of a catalog's entry counts for.
- 2026-12-25 — Nub no longer embeds registry metadata, so cached metadata is the only kind that can lack a version.
- 2026-12-26 — Added that a version which another missing peer brings comes too late, and that a linked project's version counts as one of the tree's.
