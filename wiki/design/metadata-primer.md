# Metadata primer

Every Nub binary carries registry metadata for popular packages, so a first install without a lockfile has less to ask the registry for. This is how that metadata is chosen, packed and looked up.

`generate-primer.mjs` reads the packages from the registry and writes one JSON file. The build script of `aube-resolver` packs it into the binary, and `primer.rs` unpacks one package at a time. A build without the file runs the generator, and one that can't gets an empty primer, which only costs requests.

## What a seed holds

A seed is one package: some of its versions with their dependencies, publish time and checksum, and the dist-tags that point at them. The resolver takes it for the registry's document as long as the registry could not answer differently.

By default it holds the newest 100 versions of each of the 2,000 most downloaded packages, without those that are over three years old and not the highest of their `major.minor` line. A release can pass a list of packages and versions instead (`--selection`), and the primer then holds exactly those and the targets of their dist-tags.

A seed that leaves versions out says so (`sparse`). The resolver then needs to know the highest version of every line, to recognize a pick that a missing version could outrank and fetch the package from the registry. The seed either holds that version or, with a list, names it without its metadata (`dropped_tops`). The seed is never saved to the metadata cache, where it would pass for the whole document: `--prefer-offline` would trust it, and the next resolve would refresh it over the network instead of asking the primer again.

## When its answer stands

The registry may know more than the seed. The resolver fetches the package whenever that could change the pick, and with `--offline` it takes the seed's answer.

- **A dist-tag.** It may point somewhere else by now.
- **A version the seed leaves out.** It counts when it could outrank the pick.
- **A version published since the primer was built.** Older majors and minors get releases too, so only a range that ends at the pick rules one out, an exact version for example. Versions the release-age gate still holds back don't count, so a primer younger than the gate's window has every version there is to pick.
- **An advisory.** `nub audit --fix` looks for a version without one, and the seed may lack it.
- **The `no-downgrade` check.** It compares the pick with the versions published before it, unless the pick is excluded or old enough to pass without that.

An older primer therefore answers mostly for exact versions.

## How a seed is packed

`primer_pack.rs` holds both directions, and the build script and the resolver compile the same file. A SHA-512 per version is most of a seed and does not compress, so the format is about making the rest small.

- **Field by field.** The versions of a package mostly repeat the version before, so each field is a list of runs over the versions, and each dependency is a field of its own.
- **A placeholder for the own version.** Packages of one repository depend on each other at the version they share. With the placeholder those ranges are equal, and one run covers them.
- **Random bytes outside the frame.** Checksums, and the low three bytes of the time since the version before, are stored as they are.
- **One zstd dictionary for all packages.** Most frames are a few hundred bytes, too few to compress alone. The build script trains the dictionary on the packages it packs, so it always fits them.
- **Names sorted, without the start they share.** Every sixteenth name is whole. A lookup does a binary search over those and then reads one block.

Measured on 1,996 packages with 59,626 versions, whose checksums alone are 3.82 MB. Nub 0.11.7 and older stored one rkyv archive per package, each in a zstd frame of its own:

| | Nub 0.11.7 | Packed as above |
|---|---|---|
| Packages | 7.33 MB | 4.38 MB |
| Dictionary | | 0.04 MB |
| Names and offsets | 0.14 MB | 0.03 MB |

The format has no room for some texts, a NUL byte for one, and for publish times out of order. The build script unpacks each package it has packed and leaves one that comes back different out of the primer, with a warning. The resolver then asks the registry for it.

## What a lookup costs

About 80 µs for a package, as before. The first lookup also unpacks and prepares the dictionary, which takes about 0.3 ms once per process. Nothing is unpacked at start.

Unpacking the package and building the resolver's own structures from it take about half of that each, so a smaller frame hardly shows.
