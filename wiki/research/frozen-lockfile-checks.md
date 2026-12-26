# What a frozen install refuses

A frozen install fails when the lockfile no longer fits the project. Each package manager means something else by that, so one edit can pass `npm ci` and fail `pnpm install --frozen-lockfile`. This records the rules, and how Nub follows them.

Measured on made-up workspaces: the package manager locks the project, one thing changes, and its frozen install runs. The versions are npm 11.21 and 12.2, Bun 1.3.14 and 1.5.0, Yarn 1.22 and 4.19, and pnpm 9.15, 10.34, 11.29, and 12.30. The reasons are read from each one's source.

## What each one compares

npm and Bun ask whether the lockfile still gives the same install. pnpm and Yarn 4 ask whether it still says what the manifests say. Yarn 1 looks only at the root project's ranges.

- **npm** builds a tree from the manifests, starting from the lockfile's packages, and looks every package of that tree up in the lockfile (`validateLockfile`). Range text and leftover packages are never looked at. Whether a locked package still fits depends on the kind of specifier, [below](#when-the-source-of-a-dependency-changes).
- **Bun** resolves again and compares the placed packages with the lockfile's (`Lockfile::eql`). Bun 1.5 also refuses any change to the overrides, the catalog, or `packageExtensions` (`frozen_changed_section`).
- **Yarn 1** refuses when a range of the root project has no entry (`missingPatterns`). A change in another project of the workspace passes and is installed.
- **Yarn 4** writes the new lockfile in memory and refuses if a byte differs.
- **pnpm** compares each project's ranges, as text, with the `specifiers` the lockfile holds for it, and its `dependenciesMeta` and `publishDirectory` (`satisfiesPackageManifest`), and then the settings the lockfile records (`getOutdatedLockfileSetting`).

| Changed since the lockfile was written | npm | Bun | Yarn 1 | Yarn 4 | pnpm |
| --- | --- | --- | --- | --- | --- |
| A dependency on a package that isn't locked | refuses | refuses | refuses | refuses | refuses |
| A dependency on a package another project locks | installs | installs | installs | refuses | refuses |
| A dependency removed that nothing else needs | installs | refuses | installs | refuses | refuses |
| A dependency removed that only an optional peer still names | installs | refuses (1.3 installs) | installs | refuses | refuses |
| A range the locked version still satisfies | installs | installs | refuses at the root | refuses | refuses |
| A range it doesn't satisfy | refuses | refuses | refuses at the root | refuses | refuses |
| A range replaced by a dist-tag | installs | refuses | refuses at the root | refuses | refuses |
| A range replaced by an address, a git repository, or an archive of the same version | installs | refuses | refuses at the root | refuses | refuses |
| One of those replaced by a range its version satisfies | installs | refuses | refuses at the root | refuses | refuses |
| A git branch replaced by the commit it is locked at | installs | installs | refuses at the root | refuses | refuses |
| A dependency moved to `devDependencies` | installs | installs | installs | installs | refuses |
| A project without dependencies added | refuses | refuses | installs | refuses | installs |
| A project added that declares only peer dependencies | refuses | refuses | installs | refuses | refuses (12 installs) |
| A project renamed that no other depends on | refuses | refuses | installs | refuses | installs |
| A project whose new version is out of another project's range | refuses | refuses | refuses | refuses | [by release](#when-a-linked-project-changes) |
| A project removed that nothing depends on | installs | installs (1.3 refuses) | installs | refuses | installs |
| A project excluded from the workspace, its folder kept | installs | refuses | installs | refuses | installs |
| An override added that applies | refuses | refuses | installs | refuses | refuses |
| An override added that matches nothing | installs | refuses (1.3 installs) | installs | installs | refuses |
| A catalog entry changed that nothing uses | | refuses (1.3 installs) | | installs | installs |
| A patch added | refuses (11 installs) | installs | | | refuses |
| A `file:` archive rebuilt | refuses | refuses | refuses | refuses | refuses |
| No lockfile | refuses | installs | installs | refuses | refuses |

With nothing to lock, because no project declares a dependency, pnpm 9 to 11 install without a lockfile too.

npm, and Bun since 1.4, leave a package out when only an optional peer still names it, whichever dependency brought it in. Older Bun keeps it.

npm looks for the recorded archive in its cache before it reads the file, so where the cache still has it, `npm ci` installs that one.

## When the source of a dependency changes

npm keeps a locked package or looks its new source up, by the kind of specifier the manifest has now (`depValid` in Arborist). Every other package manager compares the source too.

| Specifier | The locked package is kept when |
| --- | --- |
| A version or a range | its version satisfies it, wherever the package came from |
| A dist-tag, which is any text without characters a URL would escape | it came from a registry or from an address |
| An address | it was fetched from that address |
| A git repository | it is locked at that commit, or the lockfile records the same branch or tag |
| `file:` | it is that folder or archive |
| `npm:` alias | its version satisfies the range. The name isn't compared |

Where it isn't kept, `npm ci` fetches the new source, and fails if the version differs from the locked one. A folder always fails, since the lockfile has no entry for it. npm 12 fetches neither an address nor a git repository unless a setting allows it ([[npm-allowed-sources]]).

Nub refuses whatever npm would have to fetch first, because the lockfile has no checksum for what it would find. It also refuses an alias that names another package, where npm installs the one that is locked.

A mistyped version such as `1.1.O` counts as a tag, so npm installs what is locked. `^1.1.O` is no valid tag and fails.

Bun looks the new source up as well and compares the whole entry, so only a git specifier that leads to the locked commit passes. Nub accepts the one that names that commit.

## When a linked project changes

A dependency on another project of the workspace is locked as a link, which records a folder and no version. So a project that got another version or name since reads as unchanged, and only some package managers look at it.

Measured by changing the project after the lockfile was written, on npm 12.2, Bun 1.5, Yarn 4.9, and pnpm 9.15 to 12.30:

| Changed about the linked project | npm | Bun | Yarn 4 |
| --- | --- | --- | --- |
| Its version, out of the range | refuses | refuses | refuses |
| Its name | refuses | refuses | refuses |
| Its folder is gone | links it | refuses | refuses |
| The workspace no longer lists it | links it | refuses | refuses |

pnpm added its checks over several releases, and separately for `^1.0.0` and `workspace:^1.0.0`:

| Changed about the linked project | to 11.27 | from 11.28 | 12.0 to 12.14 | 12.15 to 12.18 | from 12.19 |
| --- | --- | --- | --- | --- | --- |
| Its version, out of a plain range | links it | refuses | links it | links it | refuses |
| Its version, out of a `workspace:` range | links it | refuses | links it | refuses | refuses |
| Its name, for a plain range | links it | links it | links it | links it | refuses |
| Its name, for a `workspace:` range | links it | links it | links it | refuses | refuses |
| Its folder is gone | links it | refuses | links it | links it | links it |
| The workspace no longer lists it | links it | links it | links it | links it | links it |

- `*`, `workspace:*`, `workspace:^`, and `workspace:~` take a project at any version, and a path such as `link:../a` takes whatever is in the folder.
- A project without a version counts as `0.0.0`.
- pnpm 12 links a folder that is gone on purpose, because a Docker build can leave out a project. It refuses one that is still there without its `package.json`, from 12.7 on. 12.7 and 12.8 refused both.
- npm links every workspace into the root's `node_modules`, so a range that the root project has for one isn't compared with its version. The name still is.
- npm links the root there too if `workspaces` lists it as `.`, and `npm ci` refuses a lockfile without that link. `./`, `*`, and `**` don't list the root.
- For a range in `peerDependencies`, Bun compares the name alone, and pnpm 11 compares nothing.
- Where a catalog holds the range, Bun compares the name alone, and pnpm 12 compares nothing. From 11.28, pnpm 11 refuses its own lockfile when a catalog's range leads to a project, whether the project fits or not.
- Yarn 1 records no link. It installs the registry's package when the project no longer fits.

An install that may write the lockfile resolves a plain range again and takes the registry's package, except in pnpm 12.0 to 12.18, which keep the link. For a version out of a `workspace:` range, Bun, pnpm 9, and pnpm from 12.15 fail. pnpm 10 to 12.14 link the project at any version.

## When a project starts to fit

The registry's package stays in the lockfile when a project of the workspace starts to fit the range: a new project, one with a new name, or one whose version moved into the range. A fresh install would link the project.

Measured by changing the workspace after the lockfile was written, for a range such as `^3.0.0`. "Install" is one that may write the lockfile:

| Package manager | A new project or name | A version that moved into the range |
| --- | --- | --- |
| npm 10.9 and 12.2 | frozen refuses a new project and links a new name, install links both | keeps the package |
| Bun 1.3 to 1.5 | frozen refuses, install links it | frozen refuses, install links it |
| Yarn 1.22 | links it | links it |
| Yarn 4.9 | frozen refuses, install keeps the package | keeps the package |
| pnpm 9.15, 10.34, 12.18, and 12.30 | keeps the package | keeps the package |

- pnpm 11 only looks for a project at exactly the version in the lockfile, with `linkWorkspacePackages` on. An install links that one, and a frozen install refuses from 11.28 on. A range in `peerDependencies` or an alias under another name doesn't count.
- Yarn 1 asks the workspace before `yarn.lock`, for the dependencies of an installed package as well. The range is the one in `resolutions` if that has the package. A stale entry stays in the file.
- A project can also have the very version that is locked from the registry. npm, Bun, Yarn 4, and pnpm keep the two apart: another project that depends on it gets the project, and an installed package gets the registry's. In Yarn 1 both get the project.
- A range that a catalog holds keeps the registry's package in Bun and pnpm, and so does one that an override changes. If the override itself changes, Bun 1.4 and 1.5 link the project, also for the dependency of an installed package.
- The table is about the range of a project. For the dependency of an installed package, npm does the same: it keeps the locked package when the version moves, and links a project or a `file:` folder that is new. Bun keeps the locked package in both columns. A package that is added later gets the project in both of them.
- A peer of an installed package goes by the table in npm. In Bun it gets the project at once.
- `npm update` links the project for all of them, with or without the name of the project, and so does `npm dedupe`. `bun update` leaves what an installed package has, unless the command names the project in Bun 1.4 or later.

## Dependencies a lockfile leaves out

A package manager can leave a declared dependency out of its lockfile, and its own frozen install has to accept the result.

- An optional dependency Bun could not resolve stays in the project's block of `bun.lock` without a row under `packages`. Bun accepts that.
- pnpm leaves an unresolved optional dependency out altogether. Its frozen install refuses the result, except from 11.28.0 in pnpm 11 and from 12.6 to 12.29. Since 12.30.0 the resolve fails in the first place. Nub takes a range such as `~12.6.0` for the newest release it can mean.
- `trustPolicy: no-downgrade` can refuse every version of an optional dependency, or of something it requires. pnpm 10 and 11 stop. pnpm 12 leaves the optional dependency out, and does the same since 12.9.0 when only something it requires is refused. Its frozen install accepts the result, but up to 12.5 not if the project itself declares the optional one. Since 12.30.0 it stops when the project itself or a local folder declares the optional one. Every release of pnpm 12 stops when the lockfile already has a version of that package, from that registry, that fits.
- A patch that matches no installed package is left out of `bun.lock` with a warning. pnpm fails the install instead.

### npm's packages for other platforms

npm can write a lockfile that lacks the optional packages for other platforms, if `node_modules` has those for one platform only ([npm/cli#4828](https://github.com/npm/cli/issues/4828)). A tool then goes without its binary on the others.

Measured with 46 releases of npm, from 7.0 to 12.2, on such a lockfile:

| npm | `npm ci` | `npm install` |
| --- | --- | --- |
| to 11.6.1 | installs without the package and says nothing | the same, and leaves the lockfile as it is |
| from 11.6.2 | refuses: `Missing: here@1.0.0 from lock file` | adds the package |

- npm looks only at what the root leads to, without going through a link. No release adds or refuses anything below a workspace package.
- npm also leaves out what the registry doesn't have, and what an override gives a version that doesn't exist. From 11.6.2 on, `npm ci` refuses the lockfile that `npm install` has just written for such a project. `--omit=optional` doesn't change that.

The lockfile doesn't tell a package that npm forgot from one that it couldn't get. Only the registry does. So Nub asks it, and only where something is missing ([[vendor/aube/crates/aube-resolver/src/asked.rs#missing_optionals]]):

- Every install asks by resolving in memory ([[vendor/aube/crates/aube/src/commands/install/resolve.rs#MissingOptionals]]). It asks once and waits ten seconds at most. Without an answer, or with `--offline`, it takes the lockfile as it is, and the next install asks again.
- An install that may write the lockfile then adds what the registry has, below a workspace package too. A version that the release age or the trust policy refuses stays out, with a warning.
- A frozen install refuses the lockfile where npm does and the project declares npm 11.6.2 or later. Otherwise it warns. With `--no-optional` it doesn't look.
- `nub pm use` and `nub import` add the packages to the lockfile they write, because no other format shows that one is missing.
- What can't be had isn't missing, so Nub takes a lockfile there that `npm ci` refuses.

Of 468 real lockfiles, 8 lack such a package below the root, and 5 more only below a workspace package. None of the 8 projects declares an npm version. `npm ci` 11.21.3 refuses these 8, and takes each once an install of Nub has added the packages.

The question took 0.05 to 0.5 seconds in these 13 projects, most of it spent waiting for the registry. The other 455 pay nothing.

### Optional packages that could not be fetched

A registry can be out of reach, answer with an error, or lack a package when a package manager asks for an optional dependency. Most go on without it, and the lockfile they write lacks the package.

Measured with an install that has no lockfile. The request failed with 403, 404, 500, or a closed connection, or the registry had no version that fits. All five gave the same result:

| Package manager | The project declares it | A package declares it | An optional package requires it |
| --- | --- | --- | --- |
| npm 11.21 and 12.2 | leaves it out | leaves it out | leaves the optional package out |
| pnpm 10.34, 11.10 to 11.29, and 12.0 to 12.8 | leaves it out | leaves it out | stops |
| pnpm 12.9 to 12.29 | leaves it out | leaves it out | leaves the optional package out |
| pnpm 12.30 | stops | leaves it out | leaves the optional package out |
| Bun 1.3 and 1.5 | leaves it out | leaves it out | stops |
| Yarn 1.22 and 4.19 | stops | stops | stops |

- npm says nothing. pnpm 10 and 11 mention what the project declares. Bun warns about each one.
- If the lockfile has a version that fits, `update` and `dedupe` stop in pnpm from 11.11 on, also for a 404 and for a version that is gone. An update with npm drops the package from the lockfile, and one with Bun does if the project declares it. `npm dedupe` keeps it. pnpm 10 drops one that a package declares.
- npm's lockfile lists what each package declares, so `npm ci` from 11.6.2 on refuses the result and `npm install` adds the package. The other formats only show that a dependency of the project is missing.

Nub stops where the project's pnpm does. Elsewhere it leaves the package out and warns, with its name and how to get it back ([[vendor/aube/crates/aube-resolver/src/unfetched.rs#UnfetchedOptionals]]):

- In npm's lockfile it lists the dependency as npm does, so the next `nub install` adds the package.
- In the other formats the next `nub install` adds what the project declares, except in Bun's, and nothing that a package declares. The warning then says to restore the lockfile and run the command again.
- A project of Nub's own stops if the lockfile has a version that fits, and warns otherwise.
- A 404 counts as a failed request if the lockfile has a version that fits. A private registry gives that answer to whoever isn't logged in. Without a version in the lockfile Nub says nothing, since that is what a package looks like that never existed.
- An optional dependency on a version that doesn't exist is left out with a warning. The lockfile records that where its format can, so a frozen install takes it. With `--offline`, a version that the cache lacks counts as a failed request, because the registry may have it.
- An optional package that requires what can't be had is left out as a whole in npm projects, in Nub's own, and from pnpm 12.9 on. Bun and older releases of pnpm stop. The trust policy uses the same code ([[vendor/aube/crates/aube-resolver/src/platform.rs#leave_out_what_needs]]).

### Archives that could not be fetched

The registry can also have the metadata of an optional package and fail to deliver its archive. Every package manager but Yarn goes on without it in a frozen install, and keeps the package in the lockfile.

Measured with an archive that fails with 404, 500, or a closed connection, and with one whose content doesn't match the checksum:

| Package manager | No lockfile, or `add` | Frozen, or a lockfile that fits | Content doesn't match |
| --- | --- | --- | --- |
| npm 11.21 and 12.2 | leaves it out | leaves it out | leaves it out |
| pnpm 10.34, and 11.10 to 11.29 | stops | leaves it out | the same as the others |
| pnpm 12.0 to 12.30 | leaves it out | leaves it out | leaves it out |
| Bun 1.3 and 1.5 | leaves it out | leaves it out | stops |
| Yarn 1.22 | stops | stops | stops |

- If an optional package requires the missing one, npm leaves the optional package out too. pnpm installs it without what it requires, so it can't be loaded. Bun stops.
- With `--offline`, an archive that isn't in the store is treated the same way by npm and pnpm.
- Once the registry has the archive, the next plain install of npm, Bun, and pnpm 10 adds the package. pnpm 11 and 12 report that everything is up to date.

Nub goes on where the project's package manager does, with a warning ([[vendor/aube/crates/aube/src/commands/install/unfetched.rs#UnfetchedArchives]]). A project of Nub's own is treated as one of pnpm 12.

- Content that doesn't match the checksum stops every install, also for an optional package.
- A package that requires the missing one is left out as npm does it, in every project.
- The next `nub install` fetches the archive again.
- A new lockfile needs a checksum for each package. If the registry's metadata has none, it comes from the archive, and an install that can't fetch that stops.

### Dependencies that nothing was linked for

After each link, Nub looks in `node_modules` for every dependency of every project that it installed ([[vendor/aube/crates/aube-linker/src/link.rs#Linker#unlinked]]).

A mistake in a lockfile reader or in a linker can leave a project without a package that the lockfile has. Without this check, the install would end with exit code 0, and only `require` would fail.

- The check runs for the isolated and the hoisted layout alike, and looks at the folders rather than at the plan. A dependency also counts as linked if a `node_modules` further up has it, up to the root of the workspace. A link to nothing doesn't count, unless the project asks for that folder itself with `link:`.
- There's no list of exceptions. What an install leaves out on purpose is taken out of the graph before the link, together with the project's row: an optional dependency for another platform, one that couldn't be fetched, and what `--prod`, `--no-optional`, or a filter skips.
- A debug build stops at the first install that lacks something, so every test that installs also tests this. A release build prints `WARN_NUB_DEPENDENCY_NOT_LINKED` with the dependency and its project, and keeps exit code 0.

## What a switch to another package manager changes

The formats don't record the same of a project's dependencies. So a lockfile converted word for word can be refused by a frozen install of the next package manager, although every version in it fits.

- **A dependency in two sections.** `bun.lock` has a row for each section of a workspace's project that declares it. The others have one. npm takes it from `devDependencies`, then `optionalDependencies`, then `dependencies`. pnpm takes it from `optionalDependencies`, then `dependencies`, then `devDependencies`, and refuses a lockfile that has it in another section, or twice.
- **The root's link to a project** is a production dependency for npm, whichever section declares it. pnpm lists it under the section that does.
- **A project's own peers** are installed by pnpm, which lists each with its range. Yarn doesn't install them.
- **The version that a package gets for a peer** is in pnpm's lockfile. npm and Bun find a peer by its place, and `npm ci` refuses one that is out of range there. Yarn's lockfile doesn't say it, so a conversion binds the peers as a resolve does.
- **A package that only an optional peer leads to** can stay in the lockfiles of pnpm and Yarn. Bun drops it if any other package in the lockfile depends on it, even one that comes with it alone (`held_at_load` in its `lockfile.rs`). One that nothing else names stays, and gets the first free place in Bun's walk. A converted `bun.lock` follows both rules ([[vendor/aube/crates/aube-lockfile/src/declared.rs#LockfileGraph#drop_what_optional_peers_hold]]).
- **A listed folder without a `package.json`** is skipped by pnpm, npm, and Yarn. Bun stops with `Workspace not found`. So a switch to Bun takes it out of `workspaces` ([[crates/nub-cli/src/pm_engine/use_nub.rs#leave_out_missing_projects]]), but for an empty folder, which can be a submodule that isn't checked out.
- **A project without a name** gets nothing installed by Bun, and Bun reads no lockfile that lists one (`Expected a string name property`). npm names it by its folder. pnpm, Yarn, and Nub install it as it is. So a converted `bun.lock` leaves it out, with the packages that only it needs.
- **A patch** is a path in `bun.lock`, a path and a hash in the lockfile of pnpm 9 and 10, and a hash from pnpm 11 on. pnpm 11 also takes the older form. pnpm 10 refuses the newer one. npm 12 puts a path and a sha512 into the entry of each patched package. No earlier npm has patches.
- **An override with the value `catalog:`** gives a dependency that text as its range in pnpm 9 and 10. From pnpm 11 on it is the range from the catalog. `bun.lock` has the text among its overrides, and its catalog has the range. So [[vendor/aube/crates/aube-lockfile/src/bun/read.rs#build_graph]] puts the two together, and an install sees that the entry changed. Bun from 1.4 on does too. Bun 1.3 writes the new entry and keeps the locked package, which a later Bun then replaces.
- **A dependency that the package manager adds** has an entry in its lockfile and in no other. The compatibility database of pnpm and Yarn gives `got@9` two packages with types. Yarn 2 and later also gives `node-gyp@latest` to a package whose scripts run it. npm and Bun install neither. Bun 1.3 refuses a `bun.lock` with an entry that nothing asks for, and `npm ci` a locked `node-gyp` that is no longer the latest.
- **What a package's own manifest says** is in no lockfile whole but npm's from version 2 on. npm and Bun link the commands and run the install scripts that their lockfile names, and no others. pnpm links no command of a package without `hasBin`. Yarn 1 reads each package. Only npm's and Bun's lockfiles say which packages have an install script. Yarn 1's and npm's version 1 name no commands either, and pnpm's says only that there are some.
- **A hash** belongs to each package of a registry in pnpm's lockfile. pnpm stops on one without: `Cannot use 'in' operator to search for 'directory' in undefined`. npm sometimes writes a package without its hash and address ([npm/cli#4263](https://github.com/npm/cli/issues/4263)), and never records a hash for what a package ships in its own archive. Yarn 2 and later have a hash of their own archive, which no other package manager can check. npm and Yarn 1 can write several hashes into one field, and pnpm can't read that (`ERR_PNPM_TARBALL_EXTRACT`).
- **The address of an archive** is in npm's and Yarn 1's lockfiles for each package. Bun's has it for a registry other than npm's. pnpm's and Yarn 2's have it where it doesn't follow from the project's registries.
- **A package from GitHub** is an archive in pnpm's lockfile, `codeload.github.com/…` with a hash, if the repository answers over HTTPS. Only otherwise is it a repository, cloned over SSH. The spelling of the range doesn't matter. npm and Bun record the commit. pnpm refuses an archive from any other address without a hash (`ERR_PNPM_MISSING_TARBALL_INTEGRITY`), and `bun.lock` can lack that one.
- **An override below a package** is `parent/child` in Yarn, `parent>child` in pnpm, and either in Bun, all for the package's own dependencies. Yarn 1 applies it only below a `parent` that the project itself depends on. npm's nested object reaches the packages further below too, as `parent/**/child` does in Yarn 1. pnpm has no form for that or for two parents, and stops on a key that it can't read.

`nub pm use` and `nub import` leave the lockfile that a first install of the next package manager writes:

- [[vendor/aube/crates/aube-resolver/src/conversion.rs#Resolver#record_sections]] settles the sections. A locked version that doesn't fit the range of the section that counts keeps its row, and a frozen install refuses the lockfile.
- [[vendor/aube/crates/aube/src/commands/install/resolve.rs#prepare_to_convert]] takes the projects' ranges from their manifests. npm and Bun install from a lockfile with older ones as long as its versions fit, and pnpm, Yarn 2 and later, and Nub compare the text. If a version doesn't fit, the lockfile keeps the ranges it had, and the next frozen install refuses it as the old one did.
- [[vendor/aube/crates/aube-resolver/src/conversion.rs#Resolver#record_overrides]] records the overrides and the peers' ranges. An override that the locked versions don't follow isn't recorded, for the same reason.
- [[vendor/aube/crates/aube-lockfile/src/lib.rs#LockfileGraph#records_manifests_for]] tells whether the old lockfile has what the new one says of each package. If not, Nub asks the registry about all of them, as npm does for version 1, and takes the store's copy of what the registry can't tell, such as offline. It names what neither has.
- [[vendor/aube/crates/aube-resolver/src/conversion.rs#read_locked_source]] reads a package from git or an archive at the locked commit or address, for its source, hash, version, and manifest. A hash in the old lockfile has to match. A package that can't be read stays as it was.
- [[vendor/aube/crates/aube/src/commands/install/resolve.rs#fill_integrity_from_registry]] gets a missing hash from the registry.
- [[vendor/aube/crates/aube-lockfile/src/lib.rs#LockfileGraph#unlink_shipped]] leaves out what a package ships itself. A resolve doesn't list it either.
- [[vendor/aube/crates/aube/src/commands/install/resolve.rs#keep_strongest_hashes]] keeps the hash that an install checks where the old lockfile has several. Two of the strongest kind both stay, since either can be the archive's.
- The project's own registries decide which addresses are recorded, as in a resolve. pnpm 11 and later refuse an address that isn't the one in the registry's metadata (`ERR_PNPM_TARBALL_URL_MISMATCH`), such as a mirror's. If the project's registry has the same archive, by its hash, [[vendor/aube/crates/aube/src/commands/install/resolve.rs#leave_mirrors]] takes the package from there.
- [[vendor/aube/crates/aube-util/src/overrides.rs#pnpm_selector]] spells the keys of `overrides` and `resolutions` for pnpm. A switch writes them so in `package.json`, or in `pnpm-workspace.yaml` for pnpm 11 and later, which don't read `resolutions`. It names what pnpm applies less widely, and what it leaves out.
- [[vendor/aube/crates/aube/src/patches.rs#complete_recorded_patches]] adds the path or the hash of a patch that the project declares as well, and what npm 12 records of it.
- [[vendor/aube/crates/aube/src/commands/install/resolve.rs#drop_yarns_node_gyp]] takes off Yarn's `node-gyp` where the registry's manifest of the package has none. `yarn.lock` lists it among the package's own.

What the database adds is in no converted `package-lock.json` or `bun.lock`: the package's row lists what its manifest has, and an entry needs a row that asks for it. A new lockfile of Nub's has both. npm and Bun take it and leave it as it is.

Between pnpm and Nub the format is the same, so the lockfile is renamed. Then only the overrides, the addresses, the aliases, the [checksums](#settings-pnpm-lockyaml-records) of pnpm 9, and [[research/pnpm-peer-copies#How many copies of a package pnpm installs#Injected projects|what it says of the projects]] are adapted. Between two majors of pnpm it stays as it is.

Yarn 2 and later have a project's patches in its ranges, in a section or in `resolutions`: `patch:foo@npm%3A1.0.0#~/.yarn/patches/foo.patch`. No other package manager reads these, and pnpm, Bun, npm 12, and Nub have `patchedDependencies` instead. So `nub pm use` puts the range from within in the place of each, and the file under the version that `yarn.lock` has ([[crates/nub-cli/src/pm_engine/yarn_patches.rs#YarnPatches]]). An entry of `resolutions` that only added the patch goes away. The files stay where they are. `nub import` leaves `package.json` alone, so it refuses such a project.

`patchedDependencies` have different homes too, and different names for a package ([[crates/nub-cli/src/pm_engine/switch_patches.rs#SwitchPatches]]):

- pnpm has them in `pnpm-workspace.yaml`, and up to pnpm 10 also in its part of `package.json`. A switch to npm 12 or Bun moves them to the top of `package.json`. Bun does the same when it converts pnpm's lockfile itself.
- Bun takes a key for the text it is. A package from a registry has its exact version there, and an archive or a git package its address in `bun.lock`: `foo@./vendor/foo.tgz` or `foo@github:acme/foo#1a2b3c4`. Bun passes over a range, a `*`, or the name alone, and installs the package without the patch. So a switch to Bun puts the version from the lockfile into the key.
- An address means nothing to pnpm, npm, and Nub, and `bun.lock` doesn't have the version of such a package. So a switch from Bun leaves the name alone in the key. It stops if the project also has a copy of the package that isn't patched.
- npm 12 looks for the name of the folder, which an alias changes. The others look for the name in the registry.

Where the next package manager would install a package without its patch, the switch stops before it writes anything. npm before 12 and Yarn 1 have no patches, and Yarn 2 and later don't read `patchedDependencies`. npm 12 refuses to patch an archive or a git package, and Bun leaves the patch out without an address in the key. A patch of a package that the lockfile doesn't have stops no switch. It's left out of the project's settings with a note, because the install after it would stop: pnpm, npm 12, and Nub refuse a patch that patches nothing. Bun only warns of one, and leaves it out of `bun.lock`, so a project of Bun's can keep the patch of a version it had before.

Bun reads the keys of pnpm's `overrides`, but not `pnpm-workspace.yaml` or the `pnpm` part of `package.json`. So a switch from pnpm to Bun moves `overrides` and `packageExtensions` to the fields of these names in `package.json` ([[crates/nub-cli/src/pm_engine/use_nub.rs#RulesForBun]]), where Bun's own migration copies them too. Bun ignores `resolutions` beside `overrides`, and pnpm 10 applies both, so they become one. `bun.lock` records what an extension adds to each package, so a conversion applies them to the manifests as it reads them.

Each package manager reads what a project decided about builds from a field of its own. So a switch writes it into the field that the next one reads ([[crates/nub-cli/src/pm_engine/builds_move.rs#BuildsMove]]). The old field stays, unless the switch moves the settings around it too, as from pnpm to Nub.

| Field | Read by | An entry is for |
| --- | --- | --- |
| `allowBuilds`, and the lists of pnpm 10 | pnpm | A name, one or more versions, or one source. A name is for packages from a registry. |
| `allowScripts` | npm, and Nub in every project | The same |
| `trustedDependencies` | Bun | A name, with all its versions and sources |
| `built` in `dependenciesMeta` | Yarn 2 and later | A name or an exact version, with all its sources |

No approval gets wider in a switch:

- **A narrow approval can be left out.** Bun has no form for one version or one source. It also builds an archive or a git package that a project depends on under a listed name, and so does Yarn. So a switch leaves out what would approve more there, and prints a note.
- **A denial goes where it counts.** Nub also builds the packages on a default list, such as `esbuild`, and an explicit denial is what stops it. Bun has no field for one, and Yarn none for a pattern or a source. These go into `allowScripts`, or `nub ci` would build a package that the project denies. npm 11 and 12 read that field too, and a `false` there stops a script that npm 11 would run. A denied package also goes off a `trustedDependencies` list that the project has already.
- **Without a list, Bun goes by one of its own,** and builds a package on it, such as `bufferutil`, although the project denies it. So a project that only denies builds gets an empty list. A project whose settings don't mention builds gets no list, as in Bun's own migration. Whatever the list says, Bun skips the scripts of `esbuild` and `sharp`, since the package for the platform has what they would fetch.
- **In Yarn, the entry for a version outranks the one for the name.** Everywhere else a denial of the name wins. So a switch to Yarn leaves out the approval of a version whose name is denied.

What a project doesn't mention isn't copied, so the default of the next package manager decides. Yarn 3 builds everything then.

Bun's own migration from pnpm copies `onlyBuiltDependencies`, a version included, which it then matches with nothing. It doesn't read `allowBuilds`, the only one of these settings that pnpm 11 has.

A `pnpm-lock.yaml` can open with a document of its own that pins pnpm. pnpm 11 and later write it. `nub.lock` has none. pnpm 9, and 10 before 10.33, can't read a lockfile that has one, and pnpm 10 from 10.33 on writes the file without it. So [[vendor/aube/crates/aube/src/package_manager_pin.rs#record_pnpm_env_lockfile]] takes it off once the project pins a pnpm below 11, whether a switch or an edit changed the pin.

## Settings `pnpm-lock.yaml` records

pnpm records its overrides, `packageExtensions`, patches, ignored optional dependencies, and the pnpmfile's checksum. A frozen install compares them, so reading the wrong copy of a setting refuses a good lockfile.

`package.json` and `pnpm-workspace.yaml` can both hold the first four, and pnpm never merges them:

| pnpm | Reads |
| --- | --- |
| 9 | `package.json` |
| 10 | `package.json` if it has the setting, else `pnpm-workspace.yaml`. `resolutions` counts as part of `overrides` |
| 11 and later | `pnpm-workspace.yaml`. `resolutions` and the `pnpm` object are ignored |

The checksums differ by major too:

| pnpm | A patch | The pnpmfile | `packageExtensions` |
| --- | --- | --- | --- |
| 9 | MD5 in base32 | MD5 in base32, of the project's own file alone | MD5 in hex |
| 10 and later | SHA-256 in hex | `sha256-` and base64 | `sha256-` and base64 |

A frozen install refuses the other form ([[vendor/aube/crates/aube-lockfile/src/pnpm/checksum.rs#RecordedHash]] has both). Nub used to write the newer one in every project. So its frozen install takes that from a pnpm 9 project as well, and the next plain install writes the older one. Where the project doesn't say which pnpm it has, the checksums in the lockfile do.

Overrides apply to a project's own `peerDependencies` too, so the lockfile holds the range that results. With `excludeLinksFromLockfile`, pnpm leaves `link:` dependencies out of the lockfile and takes them from the projects' manifests, as its hook left them.

pnpm 12 also records `addMissingPeerTypes`, and its frozen install refuses a lockfile written under another value.

A pnpmfile without hooks leaves no checksum, so the file has to be loaded before anything is compared. If that fails, because of a syntax error or a module that isn't there, nobody can say which hooks are missing, and every install stops. That holds for every pnpm and for Nub. pnpm 11 is the first to look for a `.pnpmfile.mjs`.

## Manifests a project rewrites

A project can change the manifests of what it installs, and its own. The lockfile holds the result, so a comparison with `package.json` has to make the same changes first.

| | Packages, `file:` folders, archives, repositories | Projects |
| --- | --- | --- |
| The compatibility database of pnpm and Yarn 4 | yes | not in Nub |
| `packageExtensions` in pnpm and Yarn 4 | yes | yes |
| pnpm 12's `addMissingPeerTypes` | yes | no |
| `readPackage` in the pnpmfile | yes | yes |

pnpm makes its changes in the order of the table, then applies the overrides. An extension only adds what is missing, so the first one to name a dependency wins. That is the database's in pnpm and in Yarn, then the project's own in the order they are written in. In a project of Nub's own they come before the database. An extension or a hook that lists one of the package's `dependencies` under `optionalDependencies` makes it optional and leaves its range alone.

pnpm never rewrites the manifest of a linked folder. In pnpm a selector with a range, `*` included, selects no package without a version. Yarn takes such a version to be `0.0.0`.

pnpm 9 and 10 pass their projects through the compatibility database as well. Each release has a copy of its own, and an entry that only a newer copy has would make Nub refuse a lockfile pnpm accepts, so Nub leaves the projects out.

Since 11.28.7 pnpm also compares the manifest of a `file:` folder with what the lockfile records for it, after the same changes.

`yarn.lock` lists the packages as they are published and the projects as they are written. What an extension adds to one shows only in the added dependency's own entry, so Nub extends each block as it reads it. An extension of the project's whose dependency has no entry makes the lockfile outdated. One from the database doesn't, because every release of Yarn has another copy of that.

Nub's resolve and its checks read every manifest through [[vendor/aube/crates/aube-resolver/src/manifest_rewrite.rs#rewrite_dependency]] or [[vendor/aube/crates/aube-resolver/src/manifest_rewrite.rs#rewrite_projects]], so neither can expect what the other leaves out. A frozen install accepts a folder's or an archive's entry that lacks what a rewrite adds, because Nub up to 0.11.9 left most of it out. The next plain install completes such an entry.

### The `packageExtensions` of npm and Bun

npm 12 and Bun 1.4.4 read `packageExtensions` from the root's `package.json`. Both list a package as the rules leave it and record beside it what they did, so a changed rule shows in the lockfile.

| | npm 12 | Bun 1.4.4 |
| --- | --- | --- |
| Extends | registry packages, archives, repositories | registry packages |
| Leaves alone | folders, projects | everything else |
| A dependency the package has | an error | the package's own stays |
| A peer the package has | takes the rule's range | can only become optional |
| Two rules for one package | an error | both apply |
| A rule it can't read | an error | a warning, and the rule is ignored |
| Records | a hash of the field, and per package the rule and the names in it | per package the names it added or made optional |
| Frozen install refuses | another hash | a package the rules would leave otherwise |

npm raises `lockfileVersion` to 4 for a project with rules, and keeps 4 when the rules are gone. npm 11 and Bun 1.4.3 ignore the field. Both install such a lockfile as it is, and drop the record once they write it, so npm 12 refuses the file afterwards. npm 11 keeps version 4 as it does so. Only the hash tells that npm 12 wrote the file last.

What these rules add counts as declared by the package, unlike the repairs above, which neither lockfile shows. So [[vendor/aube/crates/aube-resolver/src/recorded_extensions.rs#RecordedExtensions]] goes before every other rewrite. When a rule changed, a plain install reads the manifests of the packages it concerns again and keeps their versions, as Bun does. npm picks those versions anew, and accepts a lockfile that kept them.

A project that declares no version, or a range with older ones in it, may have a lockfile from a tool that ignored the field. Its frozen install accepts one without any trace of the rules, and the next plain install applies them.

## What a locked package may depend on

pnpm keeps a package from bringing in an archive, a git repository, or a folder. Since 11.29.0 and 12.23.0 it holds the lockfile to that as well, in a plain install as in a frozen one.

Measured with pnpm 10.34.4, 11.28.12, 11.29.0, 11.29.1, 12.22.0, 12.23.0, and 12.30.1, on lockfiles that an older one had written:

| A package from the registry is locked with | pnpm from those releases on |
| --- | --- |
| a link to a project of the workspace | installs it |
| a link or `file:` to another folder | refuses it (`LOCAL_SUBDEP_NOT_ALLOWED`), unless an override, `packageExtensions`, or the pnpmfile asks for that folder |
| an archive or a git repository | refuses it (`EXOTIC_SUBDEP`), unless `blockExoticSubdeps` is off or `trustLockfile` is on |
| any of these for a peer that the project provides | installs it |

The first row holds even where the package was published with that link, which a resolve refuses: the lockfile doesn't say where a link comes from. The settings in the third row make no difference to the second.

In a project that declares such a pnpm, [[vendor/aube/crates/aube-resolver/src/locked_subdeps.rs#refuse_locked_exotic_subdeps]] does the same, with three differences that follow from how Nub resolves:

- `blockExoticSubdeps: false` turns off the check for folders too.
- An override may bring in an archive or a repository. pnpm refuses that in a resolve as well.
- In a project with a pnpmfile, any folder passes. pnpm runs the hook again to see whether it asks for that one.

## What a plain install updates

A lockfile also copies facts from each project's `package.json` that change nothing about the install, and a plain install brings them up to date. Which ones it has depends on the package manager.

| Changed in a project | npm | Bun | pnpm |
| --- | --- | --- | --- |
| A project without dependencies added or moved | updates | updates | updates |
| `name` | updates | updates a member's | leaves |
| `version`, `bin`, `directories.bin` | updates | updates a member's (1.3 leaves) | leaves |
| `license`, `funding`, `deprecated`, `engines`, `os`, `cpu`, `libc` | updates | leaves | leaves |
| `workspaces`, `bundleDependencies`, `acceptDependencies` | updates | leaves | leaves |
| The first `preinstall`, `install`, or `postinstall` script | updates | leaves | leaves |
| `dependenciesMeta`, `publishConfig.directory` | leaves | leaves | updates |
| A description, an author, or any other script | leaves | leaves | leaves |

For all but the first two rows, npm and Bun accept the old lockfile in a frozen install. They refuse it for a project that was added, moved, or renamed, and for a version that another project's range no longer admits. npm links a workspace project at the root whatever the root asks for, so only Bun compares the root's range.

npm copies a version as it is. Bun writes one only if it is complete, so `1.0` is left out and `v1.2.3` becomes `1.2.3`.

pnpm 12 doesn't notice a new project that declares only peer dependencies.

### A project without a name

npm names the project after its folder. Bun leaves it out of the install. pnpm installs it like any other.

- **npm** links `packages/three` as `three`, and `packages/@acme/ui` as `@acme/ui` (`@npmcli/name-from-folder`). The entry in the lockfile has no `name`.
- **Bun 1.5** installs neither the project nor its dependencies, and warns if it declares any. Bun 1.3 stops with an error. Both leave a project out whose name is empty.

Nub does the same in an npm project, and follows Bun 1.5 in a Bun project ([[vendor/aube/crates/aube-util/src/engine_context.rs#NamelessMembers]]).

### A `file:` folder in a Bun project

`"tool": "file:./tool"` reads the same after the folder's own `package.json` changes. Bun has compared that with `bun.lock` since 1.4.4, in a plain install only.

Measured with Bun 1.3.14, 1.4.3, 1.4.4, and 1.5.0, by changing the folder of a locked project:

- **Up to 1.4.3,** a folder's row stays as it was first recorded, in every install.
- **From 1.4.4 on,** a plain install updates the row, also where the locked version satisfies the new range. A frozen install warns and installs what is locked, on purpose.
- **Only a folder that the root or a workspace project depends on** is read again. One that only another folder depends on isn't, in any release.

Nub goes by the project's Bun ([[vendor/aube/crates/aube-util/src/engine_context.rs#EngineContext]], `bun_compares_folders`). It compares `dependencies`, `optionalDependencies`, and `peerDependencies`. A changed name or version leaves the row alone in Bun, too.

### A `file:` folder in an npm project

npm links a folder, and with `install-links=true` it copies most of them. A copy is locked like any other package and is installed with its dependencies.

Measured with npm 11.21.3 and 12.2.3, which agree:

| Asked for | With `install-links=true` |
| --- | --- |
| `file:../lib`, outside the project | copied |
| `file:lib` or `./lib`, inside the project | copied |
| `file:./lib`, inside the project, and `file:../lib` if that leads into it | linked |
| Any folder that a copied folder depends on | copied |
| A project of the workspace, by a range or by its path | linked |

- **The entry of a copy** is the one at its place in `node_modules`, with `"resolved": "file:../lib"`, the folder's dependencies, and no `integrity`. A link has two entries: one with `"link": true`, and one for the folder itself.
- **When the setting changes,** `npm ci` refuses the lockfile, and an install rewrites it.
- **When the folder changes,** its entry stays as it is, in `npm ci`, a plain install, and an update of that package.

[[vendor/aube/crates/aube-lockfile/src/npm/read.rs#links_folder]] has the rule, and [[vendor/aube/crates/aube-lockfile/src/drift.rs#LockfileGraph#check_npm_folders]] compares it with the lockfile. Nub differs for a folder that changed: a frozen install takes the lockfile as it is, but a plain one updates the entry and the copy.

### Overrides in an npm project

`package-lock.json` doesn't record overrides. So a new one shows only in a locked package that isn't what is asked for now.

npm compares each dependency with the version that is there (`Edge.satisfiedBy` in Arborist):

- With an override that applies, the locked version has to satisfy its value. For a key with a range, such as `tool@1.1.0`, a version outside that range stays too if the declared range allows it.
- Without one, it has to satisfy the declared range.
- A path in an override starts at the root, and npm compares where it leads (`linkValid` and `tarballValid` in `dep-valid.js`). So `file:/home/me/app/stubs/ms` is the `stubs/ms` of the lockfile, also through a symbolic link to the project.

It walks from the root and doesn't go through a link (`#initTree`). What it finds wrong it places anew, and `npm ci` refuses the lockfile if that needs a version which the file doesn't have there:

| A wrong version of | The root leads to it | Only a workspace package or a `file:` folder does |
| --- | --- | --- |
| A dependency or peer that a project declares itself | refuses | refuses |
| A dependency or peer of a package | refuses | installs |
| An optional peer | installs | installs |

npm places the right version as high as it can (`PlaceDep` in Arborist) and compares the new tree with the lockfile. So a wrong copy passes where that tree needs nothing the lockfile lacks. For a copy directly below the project or package that asks:

| Above the wrong copy | `npm ci` |
| --- | --- |
| A newer one of the same package that fits, and it fits all others that find the wrong copy | installs, and they get the one above |
| Another one that fits | installs what is locked |
| None, and the wrong copy is newer than what fits | installs what is locked |
| None, and the wrong copy is older | refuses |
| One that doesn't fit | refuses |

In 433 public lockfiles that `npm ci` takes, five have such a copy. They come from tools that edit the file, and npm repairs them without a word.

npm 11 applies no override to a package that was published with a shrinkwrap, nor to what is below it (`hasShrinkwrap` in `Edge.satisfiedBy`). npm 12 does, and it no longer writes that mark.

Nub compares in the same places and does the same with a wrong copy ([[vendor/aube/crates/aube-resolver/src/asked.rs#unasked_dependency]]). A frozen install leaves the lockfile as it is, and the next plain install repairs it. In 37 made-up lockfiles with a wrong copy, npm 11.21.3 and 12.2.3 agree everywhere, and Nub does the same as they do in 34. What differs:

- **An override of a peer counts only if nothing else depends on the peer.** A resolve keeps the version that the project or another package has, so the check leaves it too. npm refuses it.
- **A copy that is too new** is refused if the wrong copy above it isn't beside the package that asks but further up. npm keeps that one.
- **A copy with dependencies that a nested override rules out** gives way to a right one above. npm keeps it, since the two are under different sets of overrides.
- **A shrinkwrap counts by its mark in the lockfile**, whatever npm the project declares. `npm ci` of npm 12 refuses such a package where Nub takes it.
- **A plain install looks below links too.** So an override takes effect there with the next install, and `npm ci` accepts the result. Without an override, a copy there with a version outside its declared range stays if another copy of the same package has the right one, because npm leaves that too.

### Nested overrides that meet

`{ "builder": { "glob": "10.0.0" } }` is for all below `builder`. The question is what a package gets that `builder` shares with others.

npm keeps a set of the overrides in force for each place in `node_modules` (`OverrideSet`). Where a second path reaches the place:

- **One set continues the other:** the more specific one holds, so a shared package gets 10.0.0. A package with an override for itself and none below it is a set of its own here.
- **Two sets ask for versions that exclude each other:** the one that npm reaches first holds for both paths. That goes by the name of the package above.
- **Two sets can agree on a version:** neither holds, even if both ask for the same one.

Nub keeps the pin in the third case, and takes the override that is declared first in the second. It judges each copy in a lockfile at its place, so what npm wrote stays.

npm lets the overrides of a package reach its peers as well. In Nub, they reach a peer only if nothing else depends on it, since a resolve links peers once all dependencies are picked. In one of 468 public npm projects this makes a difference: the pinned package is below an optional peer.

A resolve without a lockfile differs too. It gives a package one record for all its copies, so an override that reaches one copy reaches them all. In 468 public npm projects, 78 override something below another package. In one of them, `npm ci` refused Nub's new lockfile for this reason, and that project's committed lockfile stays as it is. A record for each copy would need a second key for the same version in the resolver and in the store. One project in 468 doesn't justify that.

### Resolutions in a Yarn project

`yarn.lock` doesn't list `resolutions`, but its keys show them. Yarn 4 locks a dependency under what an entry asks for, `"leaf@npm:3.0.0":`, and nothing else. Yarn 1 adds that to the declared ranges, as in `leaf@3.0.0, leaf@^1.0.0:`.

Yarn 1 lists every entry that way, whether something depends on the package or not. In Yarn 4 an entry that nothing depends on leaves no trace.

| Changed in `resolutions` since | Yarn 1 with `--frozen-lockfile` | Yarn 4 with `--immutable` |
| --- | --- | --- |
| An entry added, or its value changed | installs what it says now | refuses |
| An entry added that the locked version meets | installs that version | refuses |
| An entry removed | installs what the declared range gives | refuses |
| An entry added for a package that nothing depends on | installs | installs |

Three kinds of entries mean something else in each. A tag as the value, as in `"leaf": "latest"`, is applied by Yarn 4, and Yarn 1 leaves the entry out with a warning. A range in the key, `leaf@^1.0.0`, is for the dependencies with that range in Yarn 4, and Yarn 1 fails with it. `**` in the key is for a dependency path in Yarn 1, and Yarn 4 leaves the entry out.

Yarn 1 installs one package for each pair of a name and a range. So `"a/leaf": "3.0.0"` also moves the `leaf` of a package `b` that asks for the same range as `a`, and the project's own. Which of them comes last decides, so a plain install can leave all of them at the locked version. The next frozen install keeps that.

- **In a Yarn 1 project** Nub installs what the entries say now, and leaves `yarn.lock` as it is. [[vendor/aube/crates/aube-lockfile/src/yarn/unlocked.rs#unlocked_resolutions]] finds the dependencies that the lockfile has otherwise, and [[vendor/aube/crates/aube/src/commands/install/resolve.rs#fill_missing_entries]] resolves them. An entry for a path that Yarn already has in the lockfile stays as Yarn left it. So does one that asks for a range which another entry is for.
- **In a project of Yarn 2 or later** an install refuses the lockfile, and names the entry. [[crates/nub-cli/src/pm_engine/config_scope.rs#drop_what_yarn_ignores]] reports the entries that the project's Yarn leaves out.

## A git or archive dependency of a locked package

Every install takes such a dependency from the lockfile, but a resolve may refuse the same one. `blockExoticSubdeps` keeps out what a resolve would bring in, and pnpm's releases differ in whether that includes what is locked.

Measured with a registry package that depends on an archive at another address, and one that depends on a tag of a GitHub repository. The setting was off when pnpm wrote the lockfile, and on afterwards:

| Command | pnpm 10.34.4 | 11.28.12 | 12.22.0 | 11.29.1, 12.30.1 |
| --- | --- | --- | --- | --- |
| `install` | installs | installs | installs | refuses |
| `add` of another package | refuses | refuses | installs | refuses |
| `remove` of another package | refuses | installs | installs | refuses |
| `install` after a project was added | refuses | installs | installs | refuses |
| `update` or a new version of the package above it, `dedupe` | refuses | refuses | refuses | refuses |

pnpm 10 has the setting off by default, so that column is for a project that turns it on.

Nub keeps the locked one while something else changes (`held_source` in [[vendor/aube/crates/aube-resolver/src/resolve/driver.rs#ResolveDriver]]), since every install of that lockfile installs it anyway. All of this has to hold:

- The package above it is locked at the same version, and asks for it with the same specifier.
- The lockfile has its commit, or the same address. An install takes an archive without a checksum too, as Bun's lockfile can have one.
- A project leads to it in the lockfile. No install installs an entry that nothing leads to.
- The command updates neither of the two.

Then the locked entry is taken as it is, without asking the network. A dependency below it that is updated makes Nub read the package again, and any other commit or checksum is refused.

In a pnpm project this goes by the release: 11.29, 12.23, and later refuse it, and so does pnpm 10 where the project turns the setting on. The releases between them keep it.

## How Nub checks

Nub applies the rule of the package manager a project uses, at the major it declares, and compares text first since that settles most installs.

[[vendor/aube/crates/aube/src/commands/install/resolve.rs#accept_frozen_lockfile]] is where a frozen install takes or refuses a lockfile.

- **`package-lock.json` and `bun.lock`** are read a second time when the text differs, with each project's manifest in place of the copy the lockfile holds. The readers bind every dependency to the package the lockfile places for it, and [[vendor/aube/crates/aube-lockfile/src/declared.rs#LockfileGraph#check_declared]] refuses one that has none, or one whose version or source doesn't fit. Every locked package keeps its own dependencies as they were, except for an optional peer whose package a removed dependency brought in. What a linked directory lists under `bundleDependencies` isn't counted as missing, because npm installs a bundle only for the root project and the workspace's. So an accepted lockfile installs what it holds.
- **`pnpm-lock.yaml` and `nub.lock`** are compared as text, project by project. A project that left the workspace doesn't count. [[vendor/aube/crates/aube-util/src/engine_context.rs#pnpm_yaml_since]] has the release from which pnpm takes each setting from `pnpm-workspace.yaml`.
- **The projects of a workspace** have to be in `package-lock.json` and `bun.lock` under their names ([[vendor/aube/crates/aube-lockfile/src/recorded_projects.rs#LockfileGraph#check_frozen_projects]]). For pnpm 10 and 11, a new project is refused only if it declares something, peers and `publishConfig.directory` included. For pnpm 12 those two don't count, nor do they in a project of Nub's own.
- **A project that Bun left out.** Bun before 1.4.4 doesn't list one if the root has the registry's package of its name, in a range that the project doesn't meet. It installs nothing for that project, and refuses a `bun.lock` that has both. So a frozen install takes the lockfile as it is ([[vendor/aube/crates/aube-lockfile/src/recorded_projects.rs#LockfileGraph#bun_leaves_out]]), with a warning if the project declares dependencies. Any other install adds a project that declares some, because Bun 1.4.4 and later list it.
- **An override in an npm project** is compared with what the projects declare themselves and with every package that the root leads to. A path is compared as the lockfile records it ([[vendor/aube/crates/aube-lockfile/src/source.rs#LocalSource#declared]]). Where `npm ci` takes a wrong copy, Nub installs what npm does, and the next plain install repairs the lockfile.
- **A patch in an npm project** is compared with what npm 12 records in the package's entry ([[vendor/aube/crates/aube/src/patches.rs#npm_patch_drift]]). Earlier releases of npm drop the record. So if the project doesn't pin a newer one, a frozen install takes a lockfile without any, and the next plain install adds them. npm finds a package by its folder, so a key with the registry's name doesn't reach an alias, and `npm ci` stops if a key matches nothing. Nub applies such a patch to the alias.
- **A patch of a git package** goes by the version that pnpm writes beside the package's address. A lockfile without that version is out of date if the project patches one version of the package: the patch wouldn't find it. A patch of every version does.
- **A patch that doesn't fit** its package stops the install, but not in projects of pnpm 9 and 10 if its key names no version. pnpm 10.7 and later also have `ignorePatchFailures`, which decides it for every patch until pnpm 11 ([[vendor/aube/crates/aube-util/src/engine_context.rs#EngineContext#is_patch_lenient]]). The lockfile has the patch's hash either way, so a frozen install passes. In every release, what fit before the first miss stays applied, and a patch whose changes are in the package already counts as applied ([[vendor/aube/crates/aube-linker/src/patches.rs#apply_multi_file_patch]]).
- **`yarn.lock`** is read with the catalogs and `packageExtensions` of `.yarnrc.yml`, because Yarn 4 records the ranges that result from them. Every range must then have an entry. The file says nothing about the extensions themselves, so an install that finds everything up to date also compares every `.yarnrc.yml` with what the last install read.
- **Several patches on a package** are possible in Yarn 2 and later: more than one file in a `patch:`, or a patch on a patched package. Yarn applies them one after the other, and so does Nub ([[vendor/aube/crates/aube-lockfile/src/yarn/berry.rs#unpatched]] reads them, and [[vendor/aube/crates/aube/src/patches.rs#load_patches_for_linker]] joins the files). `patchedDependencies` has one file for each package, so `nub pm use` and `nub import` stop there ([[vendor/aube/crates/aube-lockfile/src/lib.rs#LockfileGraph#check_for_stacked_patches]]). Two workspaces can also patch a package differently, and Yarn installs a copy for each. Nub has one for each version. It takes the longer list if that starts with the shorter one, and refuses the `yarn.lock` otherwise.
- **The projects a lockfile links** are held against the ranges that lead to them, by [[vendor/aube/crates/aube-lockfile/src/project_links.rs#LockfileGraph#check_project_links]]. [[vendor/aube/crates/aube/src/commands/install/resolve.rs#link_checks]] has what each package manager compares. A frozen install refuses what the project's package manager refuses, and any other install resolves again. A project that declares no pnpm version keeps the link in a frozen install. One of Nub's own goes by what pnpm 12.19 compares, and by a catalog's range as well. For `yarn.lock` the reader decides: a workspace stands for a range only while its version is in it. In Yarn 1 it then comes before the file's own entry. A registry package with the project's name and version is another package ([[vendor/aube/crates/aube-lockfile/src/yarn/mod.rs#settle_links]]). In a pnpm 11 project the same check finds a workspace at the version that a range has locked from the registry.
- **A registry package where the range takes a project of the workspace** is refused, before anything else is compared ([[vendor/aube/crates/aube/src/commands/install/resolve.rs#replaced_members]]). npm and Bun link every project at the top of their lockfiles. In `package-lock.json` only a project without that link counts. `npm ci` accepts a registry package in the `node_modules` of the project that asks for it, beside the link, because a release can move the linked project into the range later. Bun refuses that too, so in `bun.lock` the range decides. It decides also where a catalog or an override holds it, although `bun ci` passes then: a lockfile in which the registry package took the place of a link looks the same. In a project of Nub's own a range takes a project that fits it, so the range decides in `nub.lock` as well. pnpm 12 keeps the registry package there. But Nub's next plain install would link the project, and a frozen install shouldn't pass on something that this one replaces. Peers aren't compared in any of them. `npm ci` also accepts a registry package in the place of the link if it has the project's version, and links the project. Nub refuses that one. Any other install links the project again. In an npm project it leaves the package beside the link, unless the link is new (`stays_beside` on [[vendor/aube/crates/aube-resolver/src/resolve/driver.rs#ResolveDriver]]), and `nub update -r` and `nub dedupe` link the project everywhere. In a Bun project it leaves what an installed package has. `nub import` and `nub pm use` stop at a lockfile that the project's package manager refuses for this, because the formats they write don't record these links. pnpm keeps such a package by default, and npm beside its link. So after a switch from one of them to Nub or Bun a frozen install refuses the lockfile, and `nub pm use` names each project that the next plain install links.
- **An address** that `package-lock.json`, `bun.lock`, or Yarn 1's `yarn.lock` records for a package of the configured registry has to be the one in the registry's metadata ([[vendor/aube/crates/aube/src/commands/install/fetch.rs#verify_lockfile_tarball_url]]). If the registry doesn't answer, the install fails with the error of that request.
- **A `file:` archive** the install links has to match the checksum the lockfile holds for it, in every format but Yarn 4's, which keeps six digits of it. One that `--prod`, `--filter`, or the platform leaves out isn't compared.
- **A copy that a package ships in its tarball** stays as it was published, so no format compares it with an override. npm and Bun mark the copy's entry, and only a marked one counts: a tarball can lack a package that its manifest lists, and beside the copy Bun can list, unmarked, a package that is installed for both. pnpm records the listed names alone, so there those count. [[vendor/aube/crates/aube-lockfile/src/lib.rs#LockedPackage#ships]] answers for all three. npm installs nothing for a listed package that the tarball lacks. It leaves the dependency as it is, so the package loads the copy that something else brings, and that copy stays when `--omit=dev` leaves out what brings it. Nub installs and rewrites such a lockfile the same way. Where no lockfile links that copy to the package, as in pnpm's format, [[crates/nub-phantom-scan/src/manifest.rs#Manifest#of_tree]] counts the name as undeclared. So Nub puts the package into the project, where its import finds the copy, and not into the shared store.
- **A Git package** is told by its commit. `package-lock.json` can have a hash beside one, of what npm packed itself, and npm skips the check there. pnpm writes none, and ignores one it finds. So Nub keeps a hash there only if an archive has it ([[vendor/aube/crates/aube-lockfile/src/source.rs#GitSource#is_hashed]]): Bun's, beside the first digits of a commit, and its own for a directory in a repository.

A lockfile that has more than the project needs is accepted, and the rest isn't installed. Bun refuses one with a project that was excluded from the workspace. pnpm, since 11.28.0 and 12.8.0, refuses one with a project whose folder has lost its `package.json`.

A plain install keeps comparing the text of the ranges for every format, because npm and Bun rewrite the recorded ones there as well. It also compares [everything else the lockfile copies](#what-a-plain-install-updates) from a project:

- [[vendor/aube/crates/aube-lockfile/src/recorded_projects.rs#LockfileGraph#unlisted_project]] finds a project the lockfile doesn't have, whatever that one declares.
- [[vendor/aube/crates/aube-lockfile/src/recorded_projects.rs#LockfileGraph#check_root_link]] does that for the root of an npm workspace that lists it, and finds the link of one that no longer does.
- [[vendor/aube/crates/aube-lockfile/src/recorded_projects.rs#LockfileGraph#check_projects_drift]] compares the rest. Each format has one function that says what it copies from a `package.json`. The writer writes that and the check compares with it, so a lockfile Nub has just written is never out of date.
- [[vendor/aube/crates/aube-util/src/hash.rs#manifest_install_shape_digest]] decides whether an edited `package.json` needs an install at all. It covers every field some format copies, and a test keeps it that way.

How a change is written depends on whether an installed package can depend on it:

- **A field that installs nothing**, such as `license` or `bin`, is changed in the lockfile's own text, and the rest of the file stays as it is ([[vendor/aube/crates/aube-lockfile/src/recorded_projects.rs#LockfileGraph#with_projects_now]]). So is a new `version` that every range on the project still treats the same. The root's `version` and `name` count only for a `workspace:` range, or if `workspaces` lists the root, since no other range links it.
- **Everything else** takes a normal resolve that keeps the locked versions. It needs no network: only a package that isn't locked is looked up.

A resolve isn't used for the first group because it also places packages anew.

After a frozen install that accepted a difference, the next plain install doesn't count as up to date and updates the lockfile.

npm looks for a required peer beside the package that needs it and above, but not in that package's own `node_modules`. `npm ci` refuses most lockfiles that have one there. So a plain install of an npm project takes such a lockfile as out of date and gives the peer another place, with the versions that are locked. A peer that fits nowhere else stays, as `npm install --force` leaves it, and the lockfile counts as up to date. [[vendor/aube/crates/aube-lockfile/src/lib.rs#LockfileGraph]] lists these peers as `nested_peers`.

Which folders are projects is decided in one place, [[vendor/aube/crates/aube-workspace/src/lib.rs#find_workspace_packages]]. A reader that found a folder the install doesn't count would report it as missing from the lockfile.

## Changelog

Revision history.

- 2026-12-25 — Added what a patch that doesn't fit does to an install.
- 2026-12-23 — Added what a locked package may depend on, measured with seven pnpm releases.
- 2026-12-22 — Initial publication.
- 2026-12-23 — Added what a linked directory bundles, and the declarations a plain install of an npm project compares.
- 2026-12-23 — Added what a package ships in its tarball.
- 2026-12-23 — A copy counts as shipped where npm's or Bun's lockfile marks it, no longer wherever the package lists it.
- 2026-12-23 — Added which manifests a project rewrites.
- 2026-12-23 — Added the `packageExtensions` of npm 12 and Bun 1.4.4.
- 2026-12-24 — Added what a plain install updates, projects without a name, and how an npm project's overrides are compared.
- 2026-12-24 — Added which changes to a workspace's projects are refused, and which wrong copies `npm ci` accepts.
- 2026-12-24 — Added when a resolve keeps a git or archive dependency of a locked package.
- 2026-12-24 — Added the document that pins pnpm.
- 2026-12-25 — Added what happens to an optional package whose version, archive, or required dependency can't be had.
- 2026-12-23 — Added what becomes of a listed package that the tarball lacks, also outside npm's format.
- 2026-12-23 — Corrected the order: the compatibility database comes before the project's own extensions in pnpm and Yarn. Added how `yarn.lock` is read with both.
- 2026-12-24 — Added what each package manager does when a project that the lockfile links has changed.
- 2026-12-24 — Added a registry package in the place of a workspace's project.
- 2026-12-24 — Added the project that Bun before 1.4.4 leaves out of its lockfile.
- 2026-12-24 — Added what each does when a project starts to fit a range that has the registry's package.
- 2026-12-24 — A project of Nub's own no longer keeps a registry package where the range takes a project.
- 2026-12-24 — Added what a switch to another package manager changes in the lockfile.
- 2026-12-24 — Added the required peers that `package-lock.json` has below the package that needs them.
- 2026-12-24 — Added npm's link to a root that the workspace lists.
- 2026-12-24 — Added the `file:` folders of a Bun project.
- 2026-12-24 — Added the dependencies that only pnpm's and Yarn's database, or Yarn itself, gives a package.
- 2026-12-24 — Added the patches of an npm project.
- 2026-12-24 — Added the version of a patched git package.
- 2026-12-24 — Added the keys of overrides below a package, and what a switch to pnpm does with them.
- 2026-12-24 — Added the patches of a Yarn 2+ project.
- 2026-12-24 — Added what a switch does with Yarn's patches.
- 2026-12-24 — Several of Yarn's patches on a package are applied now, not refused.
- 2026-12-24 — Added what a switch does with `patchedDependencies`.
- 2026-12-24 — **REVERSAL:** `npm ci` does look at the packages below the root, and refuses a lockfile in which one lacks an override. The page said that it looks only at what the projects declare. That holds below a link. Added which wrong copies `npm ci` takes, what npm does where nested overrides meet, and how many projects need a record for each copy.
- 2026-12-25 — Added what pnpm does with an optional dependency that its trust policy refuses.
- 2026-12-25 — Added the hash beside a Git package.
- 2026-12-25 — Added the `file:` folders that npm copies under `install-links`.
- 2026-12-25 — Added the optional packages for other platforms that npm leaves out of its lockfile.
- 2026-12-25 — Added what becomes of an optional dependency whose request fails.
- 2026-12-25 — Added what a converted lockfile says of commands and install scripts, of hashes, and of addresses, measured on npm 11.21, pnpm 10.34, Bun 1.5, and Yarn 1.22.
- 2026-12-25 — Added what a switch does with a patch that matches no locked package.
- 2026-12-25 — Added how pnpm records a package from GitHub, and what a conversion reads of packages from git and archives.
- 2026-12-25 — Added the field with several hashes.
- 2026-12-25 — Added the projects without a name.
- 2026-12-25 — Added the addresses that pnpm 11 refuses.
- 2026-12-25 — Added the ranges that are newer in `package.json` than in npm's or Bun's lockfile.
- 2026-12-25 — Added what a switch from pnpm to Bun does with the overrides and `packageExtensions`.
- 2026-12-25 — Added the listed folders without a `package.json`.
- 2026-12-25 — Added the packages that only optional peers bring in, compared with the lockfiles that Bun 1.5 repaired in five public projects.
- 2026-12-25 — Added the peers of packages in Yarn's lockfile.
- 2026-12-25 — Added what happens if an install links nothing for a dependency.
- 2026-12-25 — Added what happens to pnpm's denied builds in a switch to another package manager, measured on npm 11.21 and 12.2, Yarn 1.22, and Bun 1.5.
- 2026-12-25 — Added what a switch from pnpm to Bun does with approved builds, measured on pnpm 10.34, 11.29, and 12.30, and Bun 1.5.
- 2026-12-25 — Added what the other switches do with approved and denied builds, measured on npm 11.21 and 12.2, pnpm 10.34 and 11.29, Yarn 1.22, 3.8, and 4.19, and Bun 1.5.
- 2026-12-25 — Added the checksums of pnpm 9, measured on 9.15.9 and 10.34.10.
- 2026-12-25 — Added what `--offline` does with an optional version that the cache lacks.
- 2026-12-25 — Added how a path in an npm project's override is compared.
- 2026-12-25 — Added the entries for `resolutions` in Yarn 1's lockfile, measured on Yarn 1.22.
- 2026-12-25 — Added how recorded addresses are checked.
- 2026-12-25 — Added what a pnpmfile that doesn't load does, measured on seven pnpm releases from 9.15 to 12.30.
- 2026-12-26 — Added the `resolutions` of a Yarn project, measured on Yarn 1.22.22 and 4.19. Corrected Yarn 1 in the table: it installs with an entry that matches nothing.
- 2026-12-26 — Added a project that has the version of the locked package of its name, measured on npm 11.21, Bun 1.3, Yarn 1.22 and 4.19, and pnpm 10.34.
- 2026-12-26 — Added what an installed package gets when a project starts to fit, measured on npm 10.9, 11.21, and 12, and Bun 1.3, 1.4, and 1.5.
- 2026-12-26 — Added what a changed override does in Bun, also through a catalog, measured on Bun 1.3, 1.4, and 1.5.
