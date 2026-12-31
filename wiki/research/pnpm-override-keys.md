# What the key of an override names

A key in `overrides` names the dependencies that an override applies to: `leaf`, `leaf@^1.0.0`, `mid>leaf`. pnpm 11.13 and 12.17 added forms that older releases, npm, and Bun read in another way or not at all.

Measured with small fixtures on pnpm 10.34, 11.12, 11.13, 11.29, 12.0, 12.16, 12.17, and 12.28 to 12.30, npm 10.9 and 11.21, and Bun 1.2 and 1.4, and compared with pnpm's sources. `leaf` has the versions 1.0.0, 1.1.0, 1.2.0, and 2.0.0 in the examples.

## A name that ends in `@`

`"leaf@": "1.1.0"` gives 1.1.0 to every range that admits it, and leaves the others alone. That brings the ranges of a tree together on one version without forcing it on anybody (`converge` in pnpm).

| Package manager | `"leaf@": "1.1.0"` |
| --- | --- |
| pnpm to 11.12, npm | The same as `leaf`: replaces every range |
| pnpm from 11.13, every 12 | Replaces a plain range that admits 1.1.0, if no other override applies |
| Bun | Nothing |

What pnpm counts as such a range:

- `^1.0.0`, `1.1.0`, `*`, and an empty range, but not `^2.0.0`, `latest`, `npm:leaf@^1.0.0`, `workspace:^`, or `catalog:`.
- A range admits a prerelease only as npm has it, so `^1.0.0` doesn't take 1.3.0-beta.1.
- The range of a peer counts too, also of a peer that the project declares itself.

The value has to be a version, and the key takes no parent, pattern, or section. pnpm stops with `ERR_PNPM_INVALID_CONVERGENCE_OVERRIDE` otherwise. It also warns when every range of the package would admit a higher version by now.

## Patterns and sections

From 12.17 on, `*` stands for any part of a name, and `:prod`, `:optional`, or `:peer` behind the target names the section of the manifest that the dependency is in. Older releases ignore a pattern and refuse a section. npm and Bun know neither.

- `lea*`, `@acme/*`, `*`, and `l*f` are patterns, for a target and for a parent. `lea?` and `@*` are refused, and `!leaf` names nothing.
- `:prod` is `dependencies` alone. No section stands for `devDependencies`, and an override with one never applies there.
- A range goes before the section, as in `leaf@^1.0.0:prod`.
- A removal takes away what the key names. `"leaf:prod": "-"` leaves a package that has `leaf` as an optional dependency too with that one.

## Which one wins

Several overrides can name the same dependency. pnpm 12.17 and later go down this list, and take the first that is declared where it leaves several:

1. One with a parent before one without.
2. A parent by its name before a pattern.
3. A target by its name before a pattern.
4. One with a section before one without.
5. One for a narrower range before a wider one.
6. One for `leaf@` last.

So `mid>lea*` wins over `mi*>leaf`, and `leaf` over `lea*:prod`.

## What it does to a peer

An override that names a package's peer changes the range that the package asks for. The lockfile lists that range, and pnpm looks for the peer in it.

- `"host>leaf": "1.0.0"` gives `host` a `leaf` 1.0.0, even beside another version in the tree. A `leaf` that the project itself depends on stays what `host` gets, out of that range too.
- `"host>leaf": "-"` takes the peer away.
- An alias or a tag gives a peer no range, so `"host>leaf": "npm:other@1.0.0"` changes nothing for it.

No manifest declares what pnpm installs for a peer that nothing provides. Since 11.18 an override applies to that as well, before the versions of the tree and the lockfile, but only one without a parent or a section. With `"leaf": "npm:other@1.0.0"`, `other` is installed for such a peer.

## Patterns that go by a catalog

`"@acme/*": "catalog:"` takes each version from the catalog. From 12.30 on pnpm records one override in the lockfile for each package that the catalog has under the pattern.

It refuses such a pattern without an entry, and one beside another override for the same package. 12.17 to 12.29 refuse every pattern with `catalog:`.

## When such an override goes

A dependency keeps the version that it got from one of these, as long as its range admits that.

Only an override for a name alone, without a parent, a range, a pattern, or a section, takes its version along when it goes, in the releases that [[pnpm-version-choice#Overrides, catalogs, and hooks]] names.

## How Nub follows it

[[vendor/aube/crates/aube-util/src/overrides.rs#KeySyntax]] says what a key means to the project's package manager, and every key is read by it once. A project without a declared pnpm goes by the newest one, and so does a project of Nub's own.

- A misused `leaf@` stops an install that resolves. Keys that every pnpm refuses are skipped, since Yarn's go through the same reader.
- Nub gives no warning about an override for `leaf@` that holds a version back.
- A pattern with `catalog:` is spelled out in every release that knows patterns. Beside an override for the package by its name, that one stands.

## Changelog

What changed on this page, newest first.

- 2026-12-24 — Initial publication.
