# File names that Windows has no room for

A package is packed on macOS or Linux as a rule, where a file may be called `a:b.js`, `aux.js`, or `lib.`. Windows can't store the first and opens something else for the other two.

Measured on 2026-12-25 on Windows Server 2022 with Node 24.24, npm 11.21.3, pnpm 10.34.10 and 11.29.1, Yarn 1.22.22, and Bun 1.5.0. Each installed an archive with one such file.

## What the package managers do

All of them install such a package. They differ in the name that a file gets.

| Name in the archive | npm | Bun | pnpm | Yarn 1 |
| --- | --- | --- | --- | --- |
| `:` `?` `<` `>` `\|` | stand-in | stand-in | removed | `_` |
| `"` `*` and control characters | the file is left out | the install fails | removed | the install fails |
| `aux.js`, `con.d.ts`, `nul` | kept | kept | kept | kept |
| a dot or a space at the end | kept | kept | kept | kept |

The stand-in of a character is the one 0xF000 above it: `:` becomes U+F03A. Cygwin and WSL use the same ones, so WSL shows the file under its real name.

`redos-detector` 6.1.4 is a package that has one, `dist/__mocks__/package-json:version.d.ts`.

## Two kinds of names

A character that the disk refuses needs another name. A name that only the Windows API rewrites needs another path.

`GetFullPathNameW` turns `C:\app\lib\aux.js` into the device `\\.\aux` up to Windows Server 2022, and `lib.` into `lib` on every version. A path that starts with `\\?\` isn't rewritten. Node opens every file that way, so a module called `aux.js` loads.

A colon is dangerous as it is: `index.js:x` is a second, hidden stream of `index.js`.

## What Nub does

An archive's names get the stand-ins as they're read, by [[vendor/aube/crates/aube-util/src/path.rs#windows_file_name]], for a package and for a checkout from GitHub alike. The index in the store then has only names that the disk takes.

The other kind keeps its name. [[vendor/aube/crates/aube-util/src/path.rs#dir_for_files]] gives the linker a `\\?\` path for a package that has one, and every other package is written as before. Code that walks a package later, to copy or to hash it, starts from [[vendor/aube/crates/aube-util/src/path.rs#with_literal_names]].

## Changelog

Revision history.

- 2026-12-25 — Initial publication.
