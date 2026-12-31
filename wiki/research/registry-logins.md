# Which registry gets which login

A login is for one registry. This records where npm and pnpm keep logins, which registry gets which, and what Nub follows.

Measured with npm 11.21, pnpm 11.29, and pnpm 12.30 against local registries that record the `authorization` header of each request, and read in `pnpm11/config/reader/src` and `pnpm/crates/config/src` at `github.com/pnpm/pnpm`.

## Where logins are kept

Both read tokens from `.npmrc` files. pnpm has further places of its own.

| Place | Form | Read by |
| --- | --- | --- |
| `.npmrc` of the project and of the user | `//npm.example.com/:_authToken=…` | npm, pnpm |
| `auth.ini` beside pnpm's global `config.yaml` | the same lines | pnpm 11 and later |
| `_auth` in pnpm's global `config.yaml` | a registry's address, with scopes and their `authToken` below it | pnpm 11.10 and later |
| `pnpm_config__auth` in the environment | the same as JSON | pnpm 11.10 and later |

`pnpm login` saves a token in `auth.ini`. Releases from 12.1 to 12.15 saved it in `config.yaml`:

```yaml
_auth:
  https://npm.example.com:
    '@acme':
      authToken: …
```

`@acme` is a login for the packages of that scope, and `@` alone is one for all packages. An `_auth` in `pnpm-workspace.yaml` isn't read, since that file is committed.

## What a login in `_auth` decides

It names the registry for its packages and brings the token for it. Which other settings come first depends on the place it is in.

| Also set | Login in `config.yaml` | Login in `pnpm_config__auth` |
| --- | --- | --- |
| nothing | the login's registry | the login's registry |
| `registry` or `@acme:registry` in an `.npmrc`, or `registry` in `pnpm-workspace.yaml` | the one that is set | the login's registry |
| `npm_config_registry`, which pnpm doesn't read from 11 on | the login's registry | the login's registry |
| `pnpm_config_registry` or `--registry`, with a login for `@` | the one that is set | the one that is set |

The token goes to its own registry in each of these cases, and a scope's token only with the packages of that scope. It comes before a token for the same registry from any `.npmrc`, `auth.ini`, or `npm_config_//…` variable, and one in `pnpm_config__auth` before one in `config.yaml`.

A registry that a scope is set to isn't taken for the default registry, even if it has a login for `@`. Of several logins for `@`, the last one names the default registry. In `pnpm_config__auth` it's the one whose registry is the default anyway, if there is one.

pnpm 11.28 and 12.7 are the first that replace `${VAR}` in the token. A value in another form stops pnpm with `ERR_PNPM_INVALID_AUTH_SETTING`.

`pnpm publish` goes by the same registries, unless the package's `publishConfig` names one.

## Which file `login` writes

npm saves a token in the user's `.npmrc`, and `NPM_CONFIG_USERCONFIG` can name another file for that one. npm creates it, and the folder it is in. `npm logout` edits the same file, so an older login in `~/.npmrc` stays.

`pnpm login` and `pnpm logout` use `auth.ini`, whatever the variable names.

## How Nub does it

Nub reads what the project's package manager reads.

- **Logins in `_auth`** count in a project on pnpm 11.10 or later, for an install and for `nub publish`. [[vendor/aube/crates/aube-registry/src/config/saved_logins.rs#SavedLogins]] reads them. A value that pnpm refuses stops the command, and the error names the entry by its host and doesn't show the value.
- **`npm_config_registry`** comes before a login in `config.yaml`. Nub reads that variable in every project.
- **`nub login`, `nub logout`, and `nub config set --global`** edit the `.npmrc` that an install reads as the user's. [[vendor/aube/crates/aube/src/commands/npmrc.rs#user_npmrc_path]] names it. In a pnpm project `PNPM_CONFIG_USERCONFIG` counts too. pnpm's files are never edited, and `nub logout` names them if they have a login for the same registry.
- **A saved login is for the file's owner alone** from the first byte on, through [[vendor/aube/crates/aube-util/src/fs_atomic.rs#atomic_write_private]]. On a file system that keeps no permissions it's saved with a warning, as npm saves one there too.

## Changelog

Revision history.

- 2026-12-25 — Initial publication.
