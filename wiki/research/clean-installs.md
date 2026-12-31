# Clean installs

What the `ci` command of each package manager deletes, at which point it does, and how Nub follows it. An install that fails after the deletion leaves a project without its packages.

Measured on Linux on 2026-12-25 with npm 11.6.2 and 12.2.1, pnpm 10.34.10, 11.29.1, 12.0.0, and 12.30.1, Bun 1.3.0, and Yarn 1.22.22 and 4.19.0, in a workspace with a root and two projects.

## What goes

npm and pnpm empty the `node_modules` of every project. Bun and Yarn have no such step: `bun ci` and a frozen `yarn install` bring the tree in line with the lockfile.

| | npm 11, 12 | pnpm 11.29, 12.30 |
| --- | --- | --- |
| Hidden folders of other tools, such as `.vite` | go | stay |
| `node_modules` is a link | becomes a folder, and what it led to is emptied | becomes a folder, and what it led to stays |
| With a filter | every project is emptied, and the selected ones are installed | only the selected projects are emptied, and the packages that all of them share stay |
| A filter that selects nothing | an error, and nothing goes | nothing goes |

pnpm 10 has the command's name, but not the command.

## When it goes

npm and pnpm look at the manifests and the lockfile first, although pnpm 12.0 didn't look at the lockfile yet. What they find out after that costs the packages.

| What stops the install | npm 11, 12 | pnpm 11.29, 12.30 | pnpm 12.0 |
| --- | --- | --- | --- |
| A lockfile that can't be read, or is out of date | stay | stay | gone |
| A `package.json` that can't be read | stay | stay | stay |
| A patch file that is missing | | stay | gone |
| `engine-strict` and a package for another Node | | stay in 11, gone in 12 | gone |
| The project's `preinstall` fails | gone in 12; npm 11 runs it once the new ones are there | gone | runs once the new ones are there |
| A package that can't be downloaded | gone | gone | gone |

With Bun and Yarn, the packages are there after each of these.

## What Nub does

The old packages go right before the new ones are linked. By then every check has passed, the project's `preinstall` has run, and every package is downloaded, so a failure up to there leaves the project as it was.

There's one place for it, where an install also drops a tree that was linked in the other virtual-store mode ([[gvs-in-ci]]). [[vendor/aube/crates/aube/src/commands/install/old_tree.rs#OldTree]] lists what is there before the project's scripts run, and removes that. What a `preinstall` adds stays.

- The rules for what goes are pnpm's. In npm projects the hidden folders of other tools go too, as with npm.
- With a filter, or with `recursive-install=false`, only the projects that are installed are cleaned, as in pnpm. If the packages move from the shared store into the project, the ones that were linked before are linked again.
- What npm and Yarn record about their tree in `.package-lock.json`, `.yarn-integrity`, or `.yarn-state.yml` goes in every project, since the next install would take it for a description of the new one.
- Each package goes by its name first, in one rename. So a run that is stopped halfway leaves a package either whole or gone, and the next install adds the ones that are gone. A package that can't be renamed gets a mark before its files go, and the next install replaces it ([[vendor/aube/crates/aube-store/src/copies.rs#remove_entry]]).
- On Windows a package can't be renamed while a program has it open. An install that has to replace one compares it with the new copy, file by file. A whole one stays, and otherwise the install ends with an error that names the package ([[vendor/aube/crates/aube-linker/src/materialize.rs#place_materialized_entry]]).
- A `node_modules` that is a mount point, such as a Docker volume, is emptied and stays. A `modulesDir` outside its project isn't emptied.

A `preinstall` finds the old packages, where npm's and pnpm's find none. And while the old packages are there, an install can't link the new ones during the download, so a clean install over an existing tree takes a little longer where the shared store is empty.

## Changelog

Every revision to this document, with the date and what changed.

- 2026-12-25 — Added what an install does with a damaged package that a program has open.
- 2026-12-25 — Added how a package is removed, for a run that is stopped halfway.
- 2026-12-25 — Initial publication.
