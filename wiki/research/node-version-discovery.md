# Node version discovery and pin-file resolution

> Research target: how should Nub discover the user's installed Node binaries across version managers, and how should it resolve project pin-files (`.nvmrc`, `engines.node`, `.tool-versions`) to a specific binary at spawn time?
>
> TL;DR: ship a layered discovery — pin-file parse → PATH probe → known-layout scan — with a small mtime-keyed cache. The mechanism is a CLI behavior, not a runtime augmentation, so it runs identically in compat mode.

Sibling read: [[research/cold-start]] (why every probe costs against the budget).

## 1. Why Nub has to solve this

Nub runs the user's installed Node, and picking *which* Node the user wants is a mess of shell-specific glue:

- `nvm` is a shell function. It doesn't put a `node` on `$PATH` until the user runs `nvm use` (or an `~/.zshrc` hook fires). A Rust binary inheriting a non-interactive shell PATH will often see the wrong Node, or no Node at all.
- `.nvmrc` is a pin file, not a switch. Reading it gives a semver-ish string; mapping that to a binary is still to do.
- `engines.node` is a *range*, not a pin. The user's intent is "any Node in this range," so the operation is matching installed Nodes against the range.
- Volta intercepts `node` via shims and re-routes based on `volta.node` — but only if its shim dir is on PATH and the user invoked through it. Nub cannot assume that.
- mise activates by mutating PATH on prompt redraw. Inside a Rust child process the mutation is already baked in, but only if the shell was activated.
- asdf shims add ~120 ms per `node` invocation and re-exec through `asdf exec`. Spawning the shim makes every Nub invocation pay that cost; bypassing it ignores the user's `.tool-versions` pin.

The design goal: **`nvm use` should be unnecessary.** If the user has `.nvmrc` (or `engines.node`) and has installed the matching Node anywhere a known manager would put it, `nub script.ts` should work with no shell hook, no `use`, and no "please install" prompt for a version they already have.

## 2. Pin-file conventions matrix

Ordered by how common they are in the field and how unambiguous the format is.

A row here documents the ecosystem; it is not a claim that Nub reads the file as a pin. The priority list below names the five sources Nub actually resolves.

| File | Source/owner | Format | Aliases / ranges? | Multi-tool? |
|---|---|---|---|---|
| `package.json` `devEngines.runtime` | the devEngines proposal (npm) | An object, or an array of them, each `{ name, version, onFail? }`. Nub reads the entry whose `name` is `node`. | Both — semver ranges, plus the aliases `latest`, `node`, `lts`, `lts/<codename>`, `rc/<name>`. | Yes — an entry may name a non-Node runtime (bun/deno/workerd). With no node entry, each entry's `onFail` governs: the default is `error` for the object form and the last array element (refuses the run) and `ignore` for earlier elements; `warn` notices and defers to the next pin source. |
| `.nvmrc` | nvm | One line: version string. Optionally `v`-prefixed. Comments after `#` ignored. | Yes — `lts/*`, `lts/gallium`, `lts/iron`, `node` (latest), `system`. | No (Node only). |
| `.node-version` | nodenv, fnm, n, avn, others | One line: version string. Same shape as `.nvmrc` in practice, though `lts/*`-style aliases are unevenly supported. | Mostly version only. fnm honors `lts-latest`. | No (Node only). |
| `package.json` `engines.node` | npm convention | Semver range string (`">=22.15.0 <24"`). | Range, not alias. | Multi-engine but Node is the one we care about. |
| `package.json` `volta.node` | Volta | Exact version string. | Exact only. | Multi-tool (`volta.npm`, `volta.yarn`, `volta.pnpm`). |
| `package.json` `packageManager` | corepack / proposal | Tool@version. Doesn't pin Node directly but corepack reads it. | Exact. | Single PM entry. |
| `.tool-versions` | asdf, mise (compat) | Lines of `<tool> <version>`. Multiple versions per tool legal. Comments after `#`. | Versions, plus mise-extended (`lts`, `latest`). | Yes — many languages. |
| `mise.toml` / `.mise.toml` | mise | TOML, `[tools]` table: `node = "22"` or `node = "lts"` or array of versions. | mise-extended: `lts`, `latest`, semver-prefix, `prefix:22.15`, `sub-1:lts`, `ref:<git>`. Also `[env]` and `[tasks]` we ignore. | Yes. |
| `.mise.local.toml` / `mise.local.toml` | mise | Same shape as `mise.toml`, gitignored override. | Same. | Yes. |
| `.tool-versions` (mise variant) | mise | Same as asdf format but mise reads it too. | Same as asdf. | Yes. |
| `engines-strict` field in `.npmrc` | npm | Boolean. Doesn't pin a version, but turns `engines.node` into a hard error in npm. | N/A. | N/A. |

Out of scope:

- `.n-node-version` (the `n` tool): historically unused; `n` reads `.nvmrc` and `.node-version`.
- `proto.toml` (moonrepo's proto). Niche enough that Nub does not read it.
- `tea.lock` / `pkgx.lock`. Both can pin Node, but for an entirely different installation system; pkgx users aren't asking Nub to discover from their pkgx store.
- Renovate/Dependabot config files. These describe *update policy*, not an active pin.

### Priority order when multiple are present

When a project carries several pins at once, Nub picks the most specific signal. This is the order that shipped, in [[crates/nub-core/src/node/discovery.rs#resolve_pin_chain]] with the middle three resolved by [[crates/nub-core/src/node/discovery.rs#walk_up_for_pin]]:

1. `package.json` `devEngines.runtime` (explicit, structured, and the only one that can name a non-Node runtime).
2. `.node-version` (Node-specific).
3. `.nvmrc` (Node-specific, most common).
4. `.tool-versions` `nodejs` line (asdf/mise, polyglot — one tool among many).
5. `package.json` `engines.node` (range, often advisory rather than pin).

In a workspace both `package.json` fields come from the root, so a monorepo pins its Node once. One exception: a project whose own `devEngines.runtime` has a `node` entry with a version runs on that one. pnpm reads the field in every project too, and installs the Node for that project's scripts alone. A project's own `engines.node` says which versions the package supports, so it pins nothing there. The exception isn't for packages in `node_modules`. An install still builds the workspace's one `node_modules` with the root's Node.

The gradient is specificity of intent: a deliberately-added Node-specific pin file outranks the polyglot asdf/mise file. A project carrying only `.tool-versions`, the common asdf/mise case, never hits the conflict.

Above all five sits an explicit binary, which names a path rather than a version and so bypasses the chain entirely: the `NODE_EXECUTABLE` environment variable, else a `nodeExecutable` field in `nub.jsonc`. Its version is still detected, so the support floor and the tier split apply to it as to any pin.

A `nub.jsonc` value is a path, or a `$(command)` whose standard output is the path. The command runs through the platform shell, and a non-zero exit stops the run rather than falling back to the chain. The two forms anchor differently: a relative path against the file that declared it, a command's output against the directory the command ran in.

A folder in `node_modules` pins nothing: a package's pin files are for its own CI, and its `engines` tell what it supports. [[crates/nub-core/src/node/discovery.rs#pin_folder]] looks from the project around `node_modules` instead. No folder above a package in the shared store is the project's, so an install names the project to each dependency's script in `__NUB_INSTALLED_FOR`. The checkout of a git dependency, whose `prepare` runs before its files are in `node_modules`, counts the same. That way a script runs on the Node its build is filed under.

Nub reads no `volta.node` field and no `mise.toml`. Volta and mise participate through the shell `PATH`, which the discovery probe consults first, or through an explicit `nodeExecutable` command — `$(mise which node)` delegates to the manager without Nub carrying per-manager knowledge of its layout.

A user with both `.nvmrc` (v22.15.0) and `engines.node` (`>=22`) gets v22.15.0 — the nvmrc is the *operational* pin, `engines.node` the compatibility floor. With only `engines.node` present, Nub resolves the range against installed Nodes (§5).

Nub emits a one-line note when files disagree only if the chosen file's version doesn't satisfy the other file's constraint; otherwise it stays silent. An explicit binary is compared the same way, against the chain's winner and against `engines.node`: it is the one resolution that consults no declared source, so it is also the only one that can contradict all of them at once.

## 3. Version manager install-layout matrix

Verified by local inspection (the machine checked has nvm), project docs, and 2025–2026 write-ups. Paths are parameterized on `$HOME` (Linux/macOS) and `%LOCALAPPDATA%` / `%APPDATA%` / `%USERPROFILE%` (Windows).

| Manager | macOS / Linux layout | Windows layout | Override env var | Notes |
|---|---|---|---|---|
| **nvm** | `$NVM_DIR/versions/node/v<X.Y.Z>/bin/node`, default `~/.nvm` | n/a (nvm-windows is a separate project) | `NVM_DIR` | Aliases in `$NVM_DIR/alias/`; `default` file contains the default alias. Plain text. |
| **nvm-windows** | n/a | `%NVM_HOME%\v<X.Y.Z>\node.exe`, plus a `nodejs` symlink at `%NVM_SYMLINK%` | `NVM_HOME`, `NVM_SYMLINK` | Different project from nvm-sh/nvm. Symlink layout, not per-version `bin/` dir. |
| **fnm** | `$XDG_DATA_HOME/fnm/node-versions/v<X.Y.Z>/installation/bin/node`; default `~/.local/share/fnm/...` on Linux, `~/Library/Application Support/fnm/...` on macOS | `%LOCALAPPDATA%\fnm\node-versions\v<X.Y.Z>\installation\node.exe` | `FNM_DIR` | Note the `installation/` subdir under each version. On Windows there is no `bin/` subdir. |
| **Volta** | `$VOLTA_HOME/tools/image/node/<X.Y.Z>/bin/node`, default `~/.volta` | `%LOCALAPPDATA%\Volta\tools\image\node\<X.Y.Z>\node.exe` | `VOLTA_HOME` | Versions stored unprefixed (`22.15.0`, not `v22.15.0`). Shim dir at `$VOLTA_HOME/bin`. |
| **asdf** | `$ASDF_DATA_DIR/installs/nodejs/<X.Y.Z>/bin/node`, default `~/.asdf` | `%USERPROFILE%\.asdf\installs\nodejs\<X.Y.Z>\node.exe` (asdf on Windows is best-effort) | `ASDF_DATA_DIR` | Plugin name is `nodejs`, not `node`. Shims at `$ASDF_DATA_DIR/shims/node`. |
| **mise** | `$MISE_DATA_DIR/installs/node/<X.Y.Z>/bin/node`, default `${XDG_DATA_HOME:-~/.local/share}/mise/installs/node/...` | `%LOCALAPPDATA%\mise\installs\node\<X.Y.Z>\node.exe` | `MISE_DATA_DIR`, `XDG_DATA_HOME` | Plugin name is `node` (not `nodejs`). On macOS without `XDG_DATA_HOME` set, mise still uses `~/.local/share/mise`; it does not follow Apple's `~/Library/Application Support` convention. |
| **n** | `$N_PREFIX/n/versions/node/<X.Y.Z>/bin/node`, default `/usr/local/n/versions/node/...` | n/a (n is POSIX-only) | `N_PREFIX` | Unprefixed version dirs. `n` also drops a `node` directly into `$N_PREFIX/bin/`, which is what PATH usually points at. |
| **nodenv** | `$NODENV_ROOT/versions/<X.Y.Z>/bin/node`, default `~/.nodenv` | n/a (POSIX-only in practice) | `NODENV_ROOT` | Shims at `$NODENV_ROOT/shims`. The plugin layer is irrelevant to discovery; read `versions/`. |
| **nvs** | `$NVS_HOME/node/<X.Y.Z>/<arch>/bin/node`, default `~/.nvs` on POSIX | `%LOCALAPPDATA%\nvs\node\<X.Y.Z>\<arch>\node.exe` | `NVS_HOME` | Per-arch subdir (`x64`, `arm64`). Multi-remote support (`node`, `nightly`, `chakra`) — we want the `node/` remote. |
| **Homebrew** | `/opt/homebrew/opt/node@<X>/bin/node` (Apple Silicon), `/usr/local/opt/node@<X>/bin/node` (Intel). Unpinned `node` formula at `/opt/homebrew/bin/node`. | n/a | `HOMEBREW_PREFIX` | Versioned formulae are major-only (`node@22`, `node@24`). Exact-version discovery from brew is unreliable; treat as fallback. |
| **System package mgr** | `/usr/bin/node`, `/usr/local/bin/node` | `C:\Program Files\nodejs\node.exe` | — | Single version per machine; treat as last resort. |
| **Corepack / npmjs.org tarball** | wherever the user extracted it | wherever | — | Out of scope for autodetection. User can pass `--node`. |

Easy places to get this wrong:

- **fnm**'s `installation/` subdir sits between `v<X.Y.Z>/` and `bin/`. nvm does not have this subdir.
- **mise** uses plugin slug `node`; **asdf** uses `nodejs`. Shared scanning code must parameterize the slug.
- **nvs** has an architecture subdir between version and `bin/`.
- **Volta** stores versions unprefixed; nvm prefixes with `v`. Normalize at parse time.
- The XDG fallback for fnm and mise on macOS is `~/.local/share`, not `~/Library/Application Support`, despite fnm's docs mentioning the macOS path. Defaults differ across releases; scan both.

## 4. Discovery algorithm (strawman)

Goal: given a parsed pin (exact version, range, or alias), return a verified absolute path to a Node binary, or a structured "not installed" error.

```
discover(pin: ResolvedPin) -> Result<NodeBinary, NotInstalled>:
    candidates: Vec<NodeBinary> = []

    # Step 1. Fast path: PATH-resolved node, if it matches.
    if let Some(node_on_path) = which("node"):
        if let Some(version) = probe(node_on_path):  # cached by path+mtime
            if pin.matches(version):
                return Ok(NodeBinary { path: node_on_path, version })
        candidates.push(NodeBinary { path: node_on_path, version: ... })

    # Step 2. Enumerate installed versions across known layouts.
    for manager in [nvm, fnm, volta, asdf, mise, n, nodenv, nvs, homebrew_versioned]:
        for install in manager.scan():
            candidates.push(install)  # path + version; do not run `--version` yet

    # Step 3. Resolve pin against candidates.
    let matches: Vec<NodeBinary> = candidates.filter(|c| pin.matches(c.version))
    if matches.is_empty():
        return Err(NotInstalled { pin, scanned: managers_seen })

    # Prefer:
    #  (a) the active-shell node if it matches the pin
    #  (b) the manager whose pin file we read (e.g. .nvmrc → prefer nvm install)
    #  (c) the highest semver
    return Ok(choose(matches))
```

- **Step 1 fast path.** If PATH already resolves to a satisfying Node, the scan is skipped — the common case (the developer already ran `nvm use`, or the project's pin matches the system default). Costs one `which` plus one cached `node --version`: ~1 ms warm, ~30 ms cold.
- **Step 2 scan.** Each manager probe is a directory read, no spawn: list `<install-root>/<scan-pattern>` and parse version strings from directory names, skipping managers with non-existent install roots. On a typical dev machine 2–3 managers have anything; cost is dominated by directory enumeration — measure, but expect <5 ms total.
- **Step 3 choose.** Heuristics in order:
  1. Active-shell match wins (least surprise). The user's `which node` *is* the answer if it's compatible.
  2. Same-manager preference. If the pin file is `.nvmrc`, prefer an nvm install over a same-version asdf install; the pin file's author probably uses the matching manager. Skipped if the matching install isn't present.
  3. Highest semver in the satisfying set, so range pins pick up the freshest install.

### Per-invocation PATH adjustment

When discovery resolves a non-PATH Node, Nub prepends the chosen `bin/` dir to the child's PATH only. It does not touch the parent shell's PATH (it can't anyway) and does not write to the user's rc files.

So `nub script.ts` is self-contained: the child Node, npm, and any spawned subprocess see the right PATH; the user's shell sees what it always saw.

This composes with hijack-by-default: Nub's own shim dir is prepended ahead of the discovered Node, so `child_process.spawn('node', ...)` from inside the script re-enters Nub with the same discovery cache.

### Not-installed error

```
nub: this project's .nvmrc requests Node v22.15.0, but no
     matching install was found.

     Scanned: nvm (3 versions), fnm (not installed), Volta (1
     version), asdf (not installed), mise (not installed).

     To install:
       nvm install 22.15.0     # you appear to use nvm
       # or override for this run:
       nub --node script.ts    # use whatever node is on PATH
```

The "you appear to use" line picks the manager with the most installed Nodes — a cheap heuristic with good results.

### A Node this machine cannot start

A Linux build of Node links a few system libraries, and a base image can lack one. The loader then ends the process before Node runs, so discovery treats such a version as not usable here.

What nodejs.org's builds (and the unofficial musl ones) link beyond the C library, read with `readelf -d` from the first and last 18.x, 20.x, 22.x and 24.x and from every 25.x and 26.x up to 26.15.1:

| Build | Libraries | In a stock base image |
|---|---|---|
| glibc, x64 and arm64, 18 to 24 | `libstdc++.so.6`, `libgcc_s.so.1` | Yes on Debian, Ubuntu, Rocky Linux and Amazon Linux |
| glibc, x64 and arm64, 25.0.0 and later | the same and `libatomic.so.1` | `libatomic` is missing on all four |
| musl, x64 | `libstdc++.so.6`, `libgcc_s.so.1` | Neither is in Alpine |
| musl, arm64 | `libgcc_s.so.1` | Not in Alpine |

None of them has a RUNPATH, so only the system's own search path counts. Two checks follow (`crates/nub-core/src/node/startup.rs`):

- **Before a download, for a version Nub chooses.** With no pin, or a range pin, a release from 25.0.0 on is passed over when `dlopen("libatomic.so.1")` finds nothing. Asking the loader rather than looking for a file keeps `ld.so.conf`, `LD_LIBRARY_PATH` and each distribution's directories right without knowing them. The `Using` line names the newer release and what it lacks.
- **On disk, for every version in the store.** The first run starts it once with `--version` and reads the loader's answer. That needs no list, so it covers any library, a C library that is too old, and a mirror's own builds. A start that worked is recorded beside the version, and later runs pay one file check.

A version the user named (exact, major, `lts`, `latest`) is never swapped for another one. It is refused on the second check's evidence, with the package to install on this distribution, and the download stays in the store.

## 5. Semver resolution for `engines.node`

A range pin (`">=22.15.0 <24"`) has no canonical answer. Strategy:

```
resolve_range(range: SemverRange) -> ResolvedPin:
    installed = enumerate_all_installed_nodes()  # same Step 2 scan
    satisfying = installed.filter(|n| range.matches(n.version))

    if let Some(active) = which("node").and_then(probe):
        if range.matches(active.version):
            return Exact(active.version)  # least surprise

    if satisfying.is_empty():
        # never error on engines violations alone — degrade gracefully
        return BestEffort(active.unwrap_or(installed.highest()))

    return Exact(satisfying.highest().version)
```

Key decisions:

- **Active Node wins if it satisfies.** A user with `engines.node: ">=22"` and PATH-Node = 24.0 gets 24.0, not the highest installed 25.x. Consistent with `npm install`, whose engines check uses the active Node.
- **Never error on engines alone.** The `engines.node` field is advisory: if no installed Node satisfies, warn loudly and run with the active Node. The exception is Nub's own augmented-mode floor (Node 22.15+), a hard error with a different message.
- **Multiple ranges (peer deps).** Out of scope — only the root `package.json` is read. Workspace package.jsons' `engines.node` are ignored; peer-dep range conjunction is npm's job.
- **The `engines-strict` field in `.npmrc`.** Ignored. It is an npm-install concept and Nub's runtime path doesn't enforce it. Nub may warn on `engines-strict=true` + violation, but does not refuse to run.

### How a range is read

Every range naming a Node or package manager version is read by one type, `nub_core::tool_range::ToolRange`, over the port of npm's `semver` that installs use.

So `>= 20 < 23`, `20 - 22`, `~> 20.11` and `>=20 ||` all mean what npm says they mean.

- Comparators joined by commas (`>=22, <25`) are Cargo's grammar and npm rejects them. Nub accepts them, reads each as Cargo does, and writes npm's spelling back to `package.json`.
- Picking a version follows npm's prerelease rule: a prerelease is picked only when the range names one of the same version. Checking the Node already active against `engines.node` admits any prerelease in the range, as npm and pnpm do, so `>=20` accepts a `27.0.0-nightly` build.
- `devEngines.runtime` keeps the plain rule in both cases, as npm does.
- Installs check a dependency's `engines.node` by the same rule, and an unreadable range is a mismatch.
- An optional dependency that doesn't match is left out of `node_modules` without a warning and stays in the lockfile, as in npm and pnpm. A package something installed requires is kept, as in pnpm 11 and 12. Bun and Yarn 2 and later install either kind, so in their projects Nub does too. Yarn 1 leaves an optional one out unless `.yarnrc` sets `ignore-engines`; Nub doesn't read that option and installs it. The install records the ranges that kept a package out and runs again once the active Node meets one.
- With `engine-strict`, a required package that doesn't match stops the install. npm and pnpm have the setting, and Yarn 1 stops without it. Bun and Yarn 2 and later never compare the field, so in their projects a mismatch is only a warning ([[vendor/aube/crates/aube-lockfile/src/io.rs#LockfileKind#honors_engine_strict]]).
- A pinned Node that still has to be downloaded answers for `engines` in an install too, not the one on `PATH`. When the pin is a range, nothing is checked until a Node that meets it is there.

`tests/reference-answers/semver.json` records npm's answers for the ranges and versions the tests compare.

### Alias resolution

For `.nvmrc` containing `lts/*` or `node`:

- `lts/*`, `lts/<codename>`, `node` and `latest` → resolved against the nodejs.org release index (`index.json`, which carries each release's LTS codename), the same lookup `nub node install` uses. Provisioning fetches the index and caches it at the cache root; the discovery path that never touches the network resolves an alias against that cached copy, whatever its age, and treats an alias with no cached index as an unprovisioned pin. No codename table lives in the source, so a new LTS line needs no release of Nub.
- `system` → first `node` on PATH outside any known manager root.
 For an unrecognized alias, shell out to nvm/fnm/asdf/mise (`<manager> which`) only as a last resort, and only if that manager provided the pin file. Tolerable cost: ~30–150 ms on the cold path, cached.

## 6. Caching

Discovery is hot — every `nub` invocation does it. The cache:

- **In-memory per-invocation.** Trivial.
- **On-disk across invocations.** Single cache file at `${XDG_CACHE_HOME:-~/.cache}/nub/node-discovery.json` (Linux/macOS) / `%LOCALAPPDATA%\nub\Cache\node-discovery.json` (Windows).
- **Cache key:** `(cwd-pin-file-content-hash, set of (manager-root, manager-root-mtime), $PATH, OS)`.
- **Value:** resolved Node binary path + version.

Invalidation:

- Any pin-file content change → recompute.
- Any version-manager install-root mtime change → recompute (user installed/removed a Node).
- PATH change → recompute.
- A PATH `node`'s version is itself cached by `(path, mtime)` for auto-flag-injection, but only when the path is the binary that answered: the first probe also asks for `process.execPath`, and a path that is not that file is recorded as a shim and asked again on every launch. The discovery cache piggybacks on it.

Steady-state cost: one stat per manager root seen (typically 3–5), one read of the cache file, one PATH compare. Sub-millisecond.

Cold-cache cost: full scan. On the machine checked, 12 nvm versions + 2 `n` versions in `~/.nvm` and `/usr/local/n` cost <1 ms of directory enumeration — negligible against Node's own ~27 ms macOS spawn floor.

## 7. Compat mode interaction

Discovery is a CLI behavior, not a runtime augmentation. Under `--node` / `NODE_COMPAT=1`:

- Discovery still runs; the user's pin-file intent is honored.
- Flag injection does not run. The discovered Node is spawned with the user's argv plus nothing.
- Hooks/preloads are not registered.
- The PATH adjustment is still applied, so child processes spawned by the user's script also see the discovered Node.

Rationale: a user with `.nvmrc` saying v22 who runs `nub --node script.js` expects Nub to find v22 — they're asking for vanilla Node, not "vanilla Node plus please ignore my nvmrc." The compat flag turns off the runtime layer, not the CLI layer.

One exception: in compat mode a discovered Node older than Nub's augmented floor (22.15+) is fine. The floor is enforced, as a hard error, in augmented modes only.

## 8. How other version managers solve this

- **Volta** is the closest UX precedent, auto-switching Node from `volta.node` in `package.json` whenever the user invokes `node` through its shim. Differences: (a) Volta reads only its own pin — `.nvmrc`/`.tool-versions`/`engines` are ignored; (b) Volta requires its shim on PATH, while Nub is the binary the user invokes (`nub script.ts`); (c) Volta installs Nodes itself, and Nub never does.
- **mise** does universal pin-aware discovery, but only through shell activation or `mise exec`. Good UX if the shell hook was set up; Nub bypasses the hook requirement.
- **fnm** auto-switches on `cd` with a shell hook. Same caveat as mise.
- **Bun** ignores all of this — it *is* the Node, so there is no discovery problem. Same for **Deno**.


Nub explicitly does not install Nodes — that stays the manager's job, and Nub's error message points at the right install command for the manager the user appears to use.

## 9. Failure modes worth naming

The cases where discovery must produce an explicit error or accept a known cost, rather than fall through to whatever `node` happens to be on PATH.

- **Pin file names a version no manager installed.** Hard error with an install hint. Silently falling through to "whatever node is on PATH" is a bug-attractor.
- **PATH `node` is a Volta/asdf/mise shim that re-execs.** The PATH probe sees the shim, gets the right answer, and uses the shim path. A shim is one path whose Node depends on the directory (`mise use node@24` in one project, 26 in another), so its version is never cached: a version recorded in one project and reused in the next led Nub to inject a flag only the recorded Node accepts, which the selected Node rejects with `bad option` (exit 9). The first probe asks for `process.execPath` as well as the version, the same test uv applies to a pyenv shim through `sys.executable`; a path that is not the file that answered is a shim, re-asked with `--version` on every launch at one shim-exec (~30–120 ms). The flag caches key on `(path, version, mtime)`, so each Node a shim serves keeps its own verdicts. Resolving through the shim instead would need manager-specific knowledge.
- **A `node` on PATH that leads back to Nub.** A link or copy of Nub's own `node`, a wrapper script that runs it, and a version manager that falls back to the next `node` on PATH all turn "the real Node" back into Nub, and resolving through one starts Nub again, once per round, without end. Discovery does not try to recognise these. It runs its probes with Nub's recursion count already at the bound, so any Nub a probe reaches refuses at once; discovery skips that candidate and keeps walking PATH, and with nothing left provisions the project's pin, or fails with `ERR_NUB_NODE_SHIM_LOOP` naming it when there is no pin. Every Nub process also counts the Nub processes above it in an internal environment variable and refuses past 64 with `ERR_NUB_LAUNCH_LOOP`, which bounds a loop the probes cannot see. Launching a Node that is known to be a real binary (it answered with its own `process.execPath`, or it came from a store of real binaries) clears the count, because a real Node between two Nubs is what separates nesting from a loop: scripts can nest `node` to any depth, and a daemon that restarts itself through `node` never accumulates a count. rustup (`RUST_RECURSION_COUNT`, bound 20) and uv (`UV_RUN_RECURSION_DEPTH`, bound 100) bound their own re-entry with a similar count but no such reset, and rustup probes PATH candidates at its bound. A chain whose links clear the environment is not bounded by the count.
- **User has `nvm` in the shell but Nub launched from a GUI (no rc sourced).** Discovery finds the nvm install dir directly and ignores PATH. This is the main case Nub wins on.
- **Stale cache after `nvm install <x>`.** The manager-root mtime changes when a version is added; the cache busts on the next probe.
- **Windows path-separator landmines.** All paths above are parameterized; the parser normalizes `/` vs `\` and case-folds drive letters.
- **Symlinks.** `which node` returns the symlink and `realpath` the manager-store path. Key the cache on `realpath` so Homebrew bottle relinks and nvm symlink shuffles don't poison it forever.

## Decisions captured here

What this document settles: the pin-file priority order, the ordering of the discovery layers, and the per-manager scan order within the known-layout layer.

- **Pin priority order (as shipped):** `devEngines.runtime` > `.node-version` > `.nvmrc` > `.tool-versions` > `engines.node`. Range beats exact only when the exact pin doesn't exist on disk. No `volta.node` or `mise.toml` pin is read.
- **An explicit binary outranks the whole chain.** `NODE_EXECUTABLE` first, then `nub.jsonc` `nodeExecutable`. Naming a binary is a different act from pinning a version, so it bypasses pin files, cache, manager scan, and download alike; version detection, the floor check, and the tier split still apply.
- **A `nodeExecutable` command is resolved lazily, once per invocation.** Resolving it when configuration loads would make a broken toolchain fail the very commands that fix the configuration, so the shell runs on first use and its result is reused.
- **Two anchors, each to where its value came from.** A relative path resolves against the `nub.jsonc` that declared it, so one committed value names one binary. A command runs in the working directory, because a version manager answers per directory.
- **A failing command stops a run, not the store commands.** Running code is what the field governs, so a non-zero exit refuses there rather than quietly substituting another binary. The verbs that manage Nub's own version store still list and install: they run no user code, and a machine whose toolchain cannot answer is exactly the machine on which one needs to install a Node.
- **An explicit binary that is really Nub is refused, but a command is never handed one.** Nub's own `node` shim resolves a version by re-entering discovery, which reads the same setting again, so naming it would recurse until the process died — a hang with no output. A literal path to it is therefore refused outright. A `$(command)` instead runs with the shim directories removed from the `PATH` it sees, so asking a shell for `which node` answers with the first real Node: on a machine where the shim is installed, both honouring the answer and refusing it would be wrong, and the question is only ambiguous because Nub put its own impersonation in the way.
- **Discovery layer ordering:** PATH match → known-layout scan → not-installed error. Default per-manager scan order: nvm → fnm → Volta → mise → asdf → n → nodenv → nvs → Homebrew.
- **Where Nub chooses the version, it chooses one that starts here.** No pin and a range pin pass over a release whose system library is missing. A version the user named is kept, and refused with what to install. Shipping the library, or pointing `LD_LIBRARY_PATH` at a copy, was not taken: a child process started with an environment of its own would lose it.
- **The `engines.node` field is advisory.** Active Node wins if it satisfies; otherwise highest installed satisfier; otherwise warn and run with active.
- **Cache by pin-file hash + manager-root mtimes + PATH.** Disk cache in the XDG cache dir.
- **Compat mode still discovers.** Discovery is CLI, not runtime.

## Changelog

Every revision to this document, with the date and what changed.

- 2026-08-14 — **Correction:** the pin priority order recorded here was a strawman that the implementation did not adopt. It listed `volta.node` and `mise.toml` as pin sources — Nub reads neither — and ranked `.tool-versions` above the Node-specific files, which is the reverse of what shipped. Both statements of the order now match `discovery.rs`.
- 2026-07-30 — Initial publication.
- 2026-08-28 — Trimmed to the measured findings and current behavior.
- 2026-09-02 — Recorded that an explicit binary resolving to Nub's own `node` shim is refused rather than resolved, which previously recursed without terminating.
- 2026-09-02 — Recorded the scope of a failing `nodeExecutable` command: it refuses a run, while the version-store verbs continue.
- 2026-09-01 — Recorded the explicit-binary layer above the pin chain: `NODE_EXECUTABLE`, and the `nub.jsonc` `nodeExecutable` field with its `$(command)` form, lazy resolution, two anchors, and disagreement reporting. The note that Volta and mise participate only through `PATH` was true when written and is now superseded — a command can delegate to either.
- 2026-09-19 — Alias pins resolve against the cached release index on the offline discovery path; the codename table this section described was never the shipped mechanism.
- 2026-11-03 — A PATH `node` that is a version manager's shim is no longer cached by `(path, mtime)`: its version is read on every launch, and the flag caches key on the version too.
- 2026-11-04 — Recorded how discovery bounds a `node` that leads back to Nub: probes run at the recursion bound and skip such a candidate, every Nub process counts itself into a 64-level bound, and launching a known real Node clears the count.
- 2026-11-11 — `.nvmrc` and `.node-version` are read with `#` comments and blank lines dropped, as the conventions matrix describes for nvm. A file left with more than one line is not a pin.
- 2026-12-21 — Ranges are read by npm's grammar everywhere, through one type; recorded the comma form and where a prerelease counts.
- 2026-12-22 — Recorded that an install leaves out an optional dependency whose `engines.node` the active Node doesn't meet, and which Node answers before a pinned one is downloaded.
- 2026-12-22 — Recorded which system libraries each Node build links, and how a version this machine cannot start is passed over or refused.
- 2026-12-23 — Recorded that pins and `engines` inside `node_modules` don't count, and how a dependency's script finds the project's pin from the shared store.
- 2026-12-23 — Recorded whose `package.json` counts in a workspace, with the exception for a project that has a `devEngines.runtime` of its own.
- 2026-12-24 — Recorded for which package managers `engine-strict` stops an install.
