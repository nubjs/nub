# Folders that can't hold links

An isolated `node_modules` is made of links to folders. Some disks refuse such a link, and on a Windows share one can be made that leads nowhere.

Measured on 2026-12-24 with Node 26 on Windows Server 2022, with its own share and with Samba 4.19.5, and on Ubuntu 24.04.

## Which links work

A plain local NTFS folder takes all of them. This is what the other places do.

| Folder | Junction | Symlink |
| --- | --- | --- |
| Windows share or mapped drive, as an administrator of the server | made, but reading through it gives `ENOENT` | works |
| Windows share, as an ordinary user | `EPERM` | `EPERM`, with Developer Mode too |
| Samba share | refused | refused |
| exFAT and FAT32 on Windows | `EISDIR` | `EISDIR` |
| vfat and exFAT on Linux | – | `EPERM` |
| exFAT on macOS | – | works |

A junction holds an absolute path, and the server follows the ones on its share. A path such as `Z:\app` means nothing there.

Real symlinks do work on a share, but only an administrator of the server can make them. They're no way out for everyone else.

## What an install does there

Nub asks the folder and not the kind of disk. [[vendor/aube/crates/aube-linker/src/sys.rs#dir_links_work]] makes the links an install would make, in the same folders, and looks through them.

[[vendor/aube/crates/aube/src/commands/install/gvs.rs]] picks the layout from the answer, before anything is resolved:

- If only the shared store can't be reached, the packages go into the project.
- If no link works, `node_modules` is flat.
- If somebody chose the layout that can't be made, the install stops.

A flat tree still needs a link from one project of a workspace to another, and for a `link:` dependency. npm makes a link for each project of a workspace, used or not. [[vendor/aube/crates/aube-linker/src/sys.rs#needed_links]] has the ones something depends on, and the install stops if one of those can't be made.

The install records the layout it made, not the one the settings ask for, so the next install finds the flat tree up to date.

## Changelog

Revision history.

- 2026-12-24 — Initial publication.
- 2026-12-26 — exFAT on macOS holds links, measured on macOS 15.
