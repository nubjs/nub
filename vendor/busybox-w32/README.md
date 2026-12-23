# vendor/busybox-w32

Prebuilt [busybox-w32](https://github.com/rmyorston/busybox-w32) binaries — a
native-Win32 POSIX shell with no MSYS/Cygwin runtime — bundled as the shell
`nub run` uses to execute `package.json` script bodies on Windows. On
macOS/Linux nub uses the system `/bin/sh`; Windows ships no POSIX shell, so nub
carries this one. See `crates/nub-cli/src/cli.rs` (`build_script_command`,
`resolve_bundled_busybox`) for how it is invoked.

## Upstream

- **Project:** busybox-w32 (`rmyorston/busybox-w32`), the Windows port of BusyBox.
- **Version:** `1.39.0-FRP-6354-g5f09fb446` (commit `5f09fb446`, 2026-10-27).
- **Source:** https://frippery.org/busybox/ · https://github.com/rmyorston/busybox-w32
- **License:** GPLv2-only (see `LICENSE`). Spawned as a separate process, so it
  does not affect the license of nub's own code (FSF mere-aggregation /
  fork-and-exec). GPLv2 §3 corresponding source is vendored alongside as
  `busybox-w32-FRP-6354-g5f09fb446.tgz`.

## Files

| File | Ships as | SHA-256 |
| --- | --- | --- |
| `busybox64.exe` | win32-x64 `bin/busybox.exe` | `95343c871869cc0ab57ecec26b2f9af0370eb9c954f7e5ddd017163e4e0d09a0` |
| `busybox64u.exe` | win32-x64 `bin/busybox-unicode.exe` | `36b266923fc5765b42f5f981319f39568498fba60b53ccf26e8fc1e575e2a9a9` |
| `busybox64a.exe` | win32-arm64 `bin/busybox.exe` | `ef426a4967f0a4657343242e85c290a8fb3272c6145c230439c587a0a97f9969` |
| `busybox-w32-FRP-6354-g5f09fb446.tgz` | (not shipped) GPLv2 §3 corresponding source | `950d2c73e979e54c65c7723668406d1d6e740fc474f41516a82ddae805fbf24b` |
| `SHA256SUM` | (not shipped) upstream-published checksums | — |
| `LICENSE` | `bin/busybox-LICENSE.txt`, below the address of this directory. GPLv2 text (from the source tarball) | — |

The binaries were downloaded from `https://frippery.org/files/busybox/` and
verified byte-for-byte against upstream's published `SHA256SUM` before
committing. Upstream signs that file with the GPG key
`B43E244B92A81389CAAAA171690E10A0513DA84B`, listed at
<https://github.com/rmyorston.gpg>. The tarball isn't in it: it holds the same
files as upstream's signed Git tag. `busybox64.exe` and `busybox64u.exe` are
machine `0x8664` (x64); `busybox64a.exe` is machine `0xAA64` (arm64). The release
workflow (`.github/workflows/release.yml`) copies the arch-appropriate binaries
next to `nub.exe`.

`busybox64u.exe` is upstream's Unicode build for x64. `busybox64.exe` works in the
system's code page: a file name, an argument or a folder on `PATH` that it can't
write there reaches a script as `?`. The Unicode build needs Windows 10 1903 and
exits with an error on an older one, such as Windows Server 2019. So the x64
package has both, and nub picks one by the Windows version
(`busybox_candidates` in `crates/nub-cli/src/cli.rs`). `busybox64a.exe` is a
Unicode build too, and upstream has no other for arm64.

## Updating

Pick the new `busybox64.exe`, `busybox64u.exe` and `busybox64a.exe` from
`https://frippery.org/files/busybox/`, re-verify them against that directory's
`SHA256SUM`, replace the binaries + source tarball + `SHA256SUM` here, and update
the version, hashes, and table above. Keep the published hashes pinned in
`.github/workflows/release.yml`'s assemble step in sync (they are the release-time
integrity check).

busybox runs its own programs before the ones on `PATH`, so a program a new build
adds can replace one of Windows' in every script. Compare `busybox64.exe --list`
of both builds on Windows, and keep Windows' version of such a program as
`busybox_prologue` in `vendor/aube/crates/aube-scripts/src/lib.rs` does for `ping`.
Then run `tests/busybox-run-probe` and `tests/busybox-lifecycle-probe` on the new
build, both from a branch with their workflow's branch name.

A future option is to move these binaries out of the tree into an SRI-pinned
`external-tools.json` entry fetched from a `nubjs` mirror release (the same
supply-chain machinery the `soak` skill governs); this in-tree vendoring keeps v1
self-contained with no new repo.
