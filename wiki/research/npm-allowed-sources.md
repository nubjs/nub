# Which sources outside a registry npm installs from

npm 12 installs nothing from a git repository or a URL unless a setting allows it. In an npm project Nub reads the same four settings, with the default of the npm that the project declares.

Measured on Linux with npm 11.8 to 11.21 and 12.0 to 12.2, for dependencies of the project, of a workspace member, of a linked folder and of a registry package, and for overrides: fresh, from a lockfile with `npm install` and `npm ci`, and over an installed tree.

## The four settings

Each is `all`, `root` or `none`. `root` takes a dependency that the project's root or a workspace member asks for, and refuses it to every package.

| Setting | Decides on | Read since | Default in npm 11 | In npm 12 |
| --- | --- | --- | --- | --- |
| `allow-git` | Git repositories | 11.9 | `all` | `none` |
| `allow-remote` | Archives at a URL, the registry's own host included | 11.14 | `all` | `none` |
| `allow-file` | Archives on disk | 11.14 | `all` | `all` |
| `allow-directory` | Folders, workspace members included | 11.14 | `all` | `all` |

- **A refused optional dependency is left out**, without a message, and so is an optional package that needs a refused one. Any other ends the command with `EALLOWGIT`, `EALLOWREMOTE` and so on.
- **A new lockfile lacks what was left out**, and `npm ci` then refuses it as out of sync with `package.json`.
- **Two dependents of one source:** what the project asks for as well is the project's, so `root` installs it for the package too.
- **An override is the package's.** With `root`, an override from a package's dependency to a repository is refused, unless it is a reference such as `$ui` to one that the project has.
- **A linked folder's dependencies are a package's**, though the folder is the project's own.
- **From a lockfile the answers are the same**, except that a folder is linked without asking. A dependency that the command leaves out, such as a development one with `--omit=dev`, isn't asked about.
- **What is installed stays.** Over a complete tree npm asks about nothing it doesn't fetch.
- **A registry package with its archive on another host** falls under `allow-remote` too. npm 12 refuses it by default.
- **A value npm doesn't know** gets a warning and lets everything through. An empty variable is skipped.

## How Nub follows it

Nub reads the settings in an npm project and nowhere else. `allow-git` and `allow-remote` are `none` where every npm the project declares is 12 or later, and `all` for a range that npm 11 is in or no version at all.

- [[vendor/aube/crates/aube-resolver/src/allowed_sources.rs#SourceNotAllowedDetails]] decides on one source. A resolve asks it before anything is fetched, a frozen install and `nub fetch` before the first download, `add` before it reads the package's name, and [[vendor/aube/crates/aube-resolver/src/platform.rs#OptionalFilter]] for what to leave out.
- [[crates/nub-cli/src/pm_engine/mod.rs#npm_source_defaults]] has the defaults, and [[vendor/aube/crates/aube/src/commands/install/settings.rs#allowed_sources]] the project's values.
- `blockExoticSubdeps` holds besides. By default no registry package gets a dependency from outside a registry in a resolve, whatever npm's settings say.

Six answers differ from npm's:

- **The state of `node_modules` changes nothing.** Nub refuses over an installed tree what it would refuse in a fresh clone.
- **A linked folder counts as the project**, so `root` takes what it depends on.
- **`allow-remote` leaves registry packages alone**, wherever the registry keeps their archives. Private registries serve them from another host or path, and npm's refusal there is [an open report](https://github.com/npm/cli/issues/9796).
- **An unknown value is an error**, because it may be a misspelled `none`.
- **A resolve stops at what an optional package needs.** From a lockfile, Nub leaves both out as npm does.
- **A frozen install takes a lockfile that lacks an optional dependency**, as long as the settings still refuse that one.

## Changelog

Revision history.

- 2026-12-23 — Initial publication.
