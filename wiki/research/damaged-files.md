# Damaged files

A package manager that keeps packages for the next project takes what is on the disk for what it put there. This is what can change it in between, what an install looks at, and how a damaged package is put right.

Measured on 2026-12-25: Linux with ext4 and XFS, macOS on arm64 with APFS, and Windows Server 2022 with NTFS.

## What damages a file

A file in the store gets its name when it is complete, so an install that is killed or runs out of space leaves nothing that looks whole. Two things do.

- **A power cut.** A file system may write the name or the size of a new file to the disk well before its content.
- **A program that writes into `node_modules`**, or a person who tries something out there. On Linux and Windows a file there is a hard link to the one in the store. On macOS it's a clone, with content of its own from the first change on.

| File system | How old content has to be to survive a cut | What a cut leaves of the rest |
| --- | --- | --- |
| ext4 | about 50 seconds | empty files |
| XFS | a little longer | empty files |
| APFS | 20 to 30 seconds | a few empty files; the newest are missing |
| NTFS | between 12 and 23 seconds | files of the right size, full of zeros |

On Linux and macOS this is a copy of a disk image, taken at one moment while the image was in use. On Windows it's a hard reset of a virtual machine, 22 times. What a drive holds back by itself would come on top.

To write every file out ends that, at a price: an install of 840 packages then took 4.8 seconds in place of 1.4. Nub does it for a Node that it downloads, where one damaged file stops every command, and only outside CI.

## What an install looks at

The index of a package lists its files with their sizes and hashes. How much of it an install compares depends on the occasion.

| When | What is compared |
| --- | --- |
| On each install | the size of one file for each package |
| Once for each package, after the first start of the machine since it was written | the size of every file; on Windows, outside CI, also the content if the package was written since the last shutdown |
| With `--force`, and for a package that `patch-package` patches | the content of every file |

A power cut damages what was written shortly before it, and it always means that the machine is started again. So a package whose files are whole after a start has outlived the time in which that can happen, and nobody has to look at it again.

The date of the package's index says which ones that are. One from before the start is due for a look, and so is one from the future, after the clock was put back. If all is well, the index gets a fixed date in 1985, the one that npm gives to all files it packs ([[vendor/aube/crates/aube-store/src/first_look.rs#Store#outlived_a_start]]). So later installs only read a date.

- The mark is on each package and not on the store, because an install looks only at the packages it uses.
- A cache that a CI job restores is older than the machine it runs on. So each job looks at it once, unless the job that saved it had already looked.
- An install that is stopped in between leaves the rest due, as a package gets its date after the look.
- A package's copy in the shared store has files of its own on macOS, and elsewhere it may be linked to files that the store has replaced since. So it's looked at too, by the date of its folder ([[vendor/aube/crates/aube-store/src/copies.rs#Store#shared_copy_stays]]). One that a build or a patch has changed isn't, because it differs from the index on purpose.
- NTFS stores the size first, so sizes say nothing there after a cut. Windows notes when it was last shut down, and a package that is newer than that has its contents compared too ([[vendor/aube/crates/aube-util/src/uptime.rs#is_written_out]]). After an ordinary restart there are none. In CI only sizes are compared, since each job has a new machine.
- Several installs may look at the same time. Each puts right what it finds. A copy is replaced by renaming, so none of them sees half a package, and whoever comes second keeps the copy of the first ([[vendor/aube/crates/aube-linker/src/materialize.rs#place_materialized_entry]]).

An edit in `node_modules` isn't what this look is for. `nub install --force` puts the published package back, in the shared store as well.

What the look costs, on Linux with ext4, `node_modules` removed and all packages in the store, in milliseconds:

| Packages, layout | None is due | All are due | All are due, nothing in memory |
| --- | --- | --- | --- |
| 840, shared store | 255 → 254 | 253 → 273 | 517 → 516 |
| 2,084, shared store | 1,012 → 1,016 | 1,018 → 1,083 | 1,433 → 1,452 |
| 840, the project's own copies | 246 → 244 | 248 → 248 | 486 → 466 |
| 2,084, the project's own copies | 983 → 1,000 | 1,024 → 990 | 1,317 → 1,248 |

The first number is without the look. That is on a fast disk. On one that does about 3,000 reads a second, with nothing in memory, the shared store takes longer, for the lists of all folders in it: 3.5 seconds in place of 2.4 with 840 packages, and 13.3 in place of 8.7 with 2,084. On macOS, on a virtual machine with three cores and nothing in memory, 840 packages took about 0.6 seconds in the store and 0.6 in the shared store.

That's why it happens once. On each install, 28,500 files would take 10 ms on Linux, 59 on macOS, and 115 on Windows, with three or four threads and everything in memory.

## How it is put right

A package that has to be fetched again was damaged or never there, so the copies made of it before can't be trusted either.

- Each copy, in the shared store and in the project, gets a small empty file as a mark. Whoever links the package next puts a new copy in its place. The mark is on the disk, so this holds for the next project too, and after an install that stopped halfway ([[vendor/aube/crates/aube-store/src/copies.rs#copy_stays]]).
- A file with other content makes way for a new one and isn't written over, so what is linked to it stays as it is.
- A build in the cache comes with a hash of its files. If they differ, the script runs again ([[build-reuse]]).
- If the record of the last install can't be read, nothing in `node_modules` is taken for granted.
- A package that `patch-package` patches gets files of its own in the project, so the patch reaches no other project ([[vendor/aube/crates/aube/src/patch_package.rs#patched_packages]]).
- A Node counts if its program has content. It's written out to the disk before its folder gets its name ([[crates/nub-core/src/kept.rs#sync_tree]]).

A project that is up to date isn't looked into, except with `--force`.

## Prior art

Other systems that keep files by their content weigh the same two costs, that of writing out and that of looking.

- Nix and Guix can write a package out before they register it, with [`sync-before-registering`](https://nix.dev/manual/nix/latest/command-ref/conf-file#conf-sync-before-registering) and [`fsync-store-paths`](https://nix.dev/manual/nix/latest/command-ref/conf-file#conf-fsync-store-paths). Both are off by default.
- Git can write many objects out with one flush of the disk ([`core.fsyncMethod=batch`](https://git-scm.com/docs/git-config#Documentation/git-config.txt-corefsyncMethod)).
- pnpm notes for each file when it was last checked, and checks it again if its date is newer. Nub notes it once for each package.
- npm keeps whole archives and hashes each one when it reads it.

## Changelog

Every revision to this document, with the date and what changed.

- 2026-12-25 — Initial publication.
