#!/usr/bin/env node
import { spawnSync } from 'node:child_process'
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { dirname, resolve } from 'node:path'
import { selectChosen, selectVersions } from './primer-select.mjs'

const args = new Map()
for (let i = 2; i < process.argv.length; i++) {
  const arg = process.argv[i]
  if (!arg.startsWith('--')) throw new Error(`unexpected argument: ${arg}`)
  const [key, inline] = arg.slice(2).split('=', 2)
  if (key === 'popular-names-only') {
    if (inline !== undefined) throw new Error('--popular-names-only does not take a value')
    args.set(key, true)
    continue
  }
  args.set(key, inline ?? process.argv[++i])
}

const top = Number(args.get('top') ?? 2000)
// Keep this default in sync with `DEFAULT_VERSION_CAP` in
// crates/aube-resolver/build.rs and `AUBE_PRIMER_VERSION_CAP` in
// .github/workflows/release.yml — the calibrated trade-off is
// documented in the build.rs comment.
const versionsArg = args.get('versions') ?? '100'
const versions = versionsArg === 'all' ? Infinity : Number(versionsArg)
// Age prune on top of the count cap — see `selectVersions`. `none` disables.
const pruneAgeArg = args.get('prune-age-days') ?? '1095'
const pruneAgeDays = pruneAgeArg === 'none' ? Infinity : Number(pruneAgeArg)
const out = resolve(args.get('out') ?? `crates/aube-resolver/data/primer-top${top}.json`)
const namesFile = args.get('names')
// `{ "<name>": ["<version>", …] }`, a scored pick made elsewhere (the release
// downloads one from a private pipeline): the primer then holds exactly those
// packages at those versions, plus their dist-tag targets, instead of the
// newest `--versions` of the top `--top` names. The pick is the only input;
// the fetch, the emitted fields and the blob layout stay this script's.
const selectionFile = args.get('selection')
const concurrency = Number(args.get('concurrency') ?? 8)
const namesUrl = args.get('names-url') ?? 'https://raw.githubusercontent.com/jdx/aube-primer-packages/main/data/packages.json'
const popularNamesOut = args.get('popular-names-out')
const popularNamesOnly = args.has('popular-names-only')
const popularNamesUrl =
  args.get('popular-names-url') ??
  'https://raw.githubusercontent.com/jdx/aube-primer-packages/main/data/popular.json'

if (!Number.isInteger(top) || top < 1) throw new Error('--top must be a positive integer')
if (versions !== Infinity && (!Number.isInteger(versions) || versions < 1)) {
  throw new Error('--versions must be a positive integer or "all"')
}
if (pruneAgeDays !== Infinity && (!Number.isInteger(pruneAgeDays) || pruneAgeDays < 1)) {
  throw new Error('--prune-age-days must be a positive integer or "none"')
}
if (!Number.isInteger(concurrency) || concurrency < 1) throw new Error('--concurrency must be a positive integer')
if (popularNamesOnly && !popularNamesOut) {
  throw new Error('--popular-names-only requires --popular-names-out')
}

if (popularNamesOut) {
  const popularNames = validatePopularNames(await fetchPopularNames(popularNamesUrl), popularNamesUrl)
  await mkdir(dirname(resolve(popularNamesOut)), { recursive: true })
  await writeFile(resolve(popularNamesOut), `${JSON.stringify(popularNames)}\n`)
  console.error(`wrote ${popularNames.length} popular package names to ${resolve(popularNamesOut)}`)
}
if (popularNamesOnly) process.exit(0)

const selection = selectionFile ? parseSelection(await readFile(selectionFile, 'utf8'), selectionFile) : null
const names = selection
  ? [...selection.keys()]
  : namesFile
    ? parseNames(await readFile(namesFile, 'utf8'), namesFile)
    : await fetchPopularNames(namesUrl)
if (!Array.isArray(names)) throw new Error('package-name source must be a JSON array')
const wanted = selection ? names : names.slice(0, top)

// Fetched `concurrency` at a time; the primer keeps `wanted`'s order.
const seeds = new Array(wanted.length)
let next = 0
await Promise.all(
  Array.from({ length: Math.min(concurrency, wanted.length) }, async () => {
    while (next < wanted.length) {
      const index = next++
      const name = wanted[index]
      const chosen = selection?.get(name)
      const scope = chosen ? `${chosen.size} chosen` : versions === Infinity ? 'all versions' : `latest ${versions}`
      console.error(`[${index + 1}/${wanted.length}] ${name} (${scope})`)
      seeds[index] = await packumentSeed(name, versions, chosen)
    }
  }),
)
const primer = {}
for (const [index, name] of wanted.entries()) if (seeds[index]) primer[name] = seeds[index]

await mkdir(dirname(out), { recursive: true })
const raw = Buffer.from(`${JSON.stringify(primer)}\n`)
if (out.endsWith('.json')) {
  await writeFile(out, raw)
} else {
  const zstd = spawnSync('zstd', ['-q', '-19', '-f', '-o', out], { input: raw, stdio: ['pipe', 'inherit', 'inherit'] })
  if (zstd.status !== 0) throw new Error('zstd compression failed')
}
console.error(`wrote ${Object.keys(primer).length} packages to ${out}`)

async function packumentSeed(name, keepVersions, chosen) {
  const url = `https://registry.npmjs.org/${encodePackageName(name)}`
  // Request the *full* packument, NOT the abbreviated corgi
  // (`application/vnd.npm.install-v1+json`). Corgi omits the `time`
  // map, and the primer needs per-version publish times so the
  // resolver can honor `minimumReleaseAge` / `trustPolicy` straight
  // from the bundled seed instead of refetching the full packument
  // live for every primed package (a serialized refetch in the BFS
  // pick loop — the cold-install cliff this seed exists to avoid).
  // The accept header must list *only* `application/json`: npm's
  // content negotiation prefers corgi whenever it is named or a
  // `*/*` wildcard is present, regardless of the q-values, so adding
  // either silently drops us back to a time-less response.
  const { res, body: full } = await fetchBodyWithRetry(
    url,
    {
      headers: { accept: 'application/json' },
    },
    (res) => res.json(),
  )
  if (!res.ok) {
    console.error(`  skipped: HTTP ${res.status}`)
    return null
  }
  const { selected, sparse, droppedTops = [] } = chosen
    ? selectChosen(full, chosen)
    : selectVersions(full, keepVersions, pruneAgeDays)
  if (!selected.length) {
    console.error('  skipped: none of the chosen versions is published')
    return null
  }
  const packument = {
    n: full.name ?? name,
    m: full.modified,
    d: trimDistTags(full['dist-tags'], selected),
    v: selected.map((v) => ({
      v,
      t: full.time?.[v],
      m: trimVersion(full.versions[v]),
    })),
  }
  return {
    e: res.headers.get('etag'),
    lm: res.headers.get('last-modified'),
    ...(sparse ? { sp: true } : {}),
    ...(droppedTops.length ? { dr: droppedTops } : {}),
    p: packument,
  }
}

function trimDistTags(tags = {}, selected) {
  const out = {}
  for (const [tag, version] of Object.entries(tags)) {
    if (selected.includes(version)) out[tag] = version
  }
  return out
}

function trimVersion(v = {}) {
  return {
    d: stringMap(v.dependencies),
    p: stringMap(v.peerDependencies),
    pm: peerDepMetaMap(v.peerDependenciesMeta),
    o: stringMap(v.optionalDependencies),
    b: bundledDependencies(v.bundledDependencies ?? v.bundleDependencies),
    dt:
      typeof v.dist?.tarball === 'string'
        ? {
            // Omit the tarball URL when it matches the deterministic
            // `{registry}/{name}/-/{unscoped}-{version}.tgz` pattern.
            // The runtime synthesizes that form from name+version, so
            // dropping it shaves ~20% of primer bytes. A handful of
            // legacy publishes (e.g. handlebars@1.0.2-beta -> `1.0.2beta`
            // in the basename) diverge from the pattern and still need
            // the field.
            t: deterministicTarball(v.name, v.version) === v.dist.tarball ? undefined : v.dist.tarball,
            i: typeof v.dist.integrity === 'string' ? v.dist.integrity : undefined,
            a: hasProvenance(v.dist.attestations),
          }
        : undefined,
    // `os`, `cpu`, `libc`, `engines`, `license`, `funding` and `bin` as
    // served: npm's and bun's lockfiles copy the declared shape, and the
    // resolver parses each the way the registry client does.
    os: declaredJson(v.os),
    cpu: declaredJson(v.cpu),
    libc: declaredJson(v.libc),
    e: declaredJson(v.engines),
    l: declaredJson(v.license),
    f: declaredJson(v.funding),
    n: npmOnlyJson(v),
    bin: declaredJson(v.bin),
    bd: typeof v.directories?.bin === 'string' && v.directories.bin ? v.directories.bin : undefined,
    // The full document has `scripts`, not the registry's computed flag.
    h: v.hasInstallScript === true || declaresInstallScript(v.scripts) || undefined,
    x: typeof v.deprecated === 'string' && v.deprecated ? v.deprecated : undefined,
    u: hasTrustedPublisher(v._npmUser),
  }
}

function declaresInstallScript(scripts) {
  return ['preinstall', 'install', 'postinstall'].some(
    (key) => typeof scripts?.[key] === 'string' && scripts[key] !== '',
  )
}

function stringMap(value) {
  if (typeof value !== 'object' || !value || Array.isArray(value)) return undefined
  const out = Object.fromEntries(Object.entries(value).filter(([, v]) => typeof v === 'string'))
  return Object.keys(out).length ? out : undefined
}

function peerDepMetaMap(value) {
  if (typeof value !== 'object' || !value || Array.isArray(value)) return undefined
  const out = {}
  for (const [name, meta] of Object.entries(value)) {
    if (typeof meta === 'object' && meta && typeof meta.optional === 'boolean') {
      out[name] = { optional: meta.optional }
    }
  }
  return Object.keys(out).length ? out : undefined
}

function bundledDependencies(value) {
  if (value === true) return true
  if (Array.isArray(value)) return value.filter((v) => typeof v === 'string')
  return undefined
}

function unscopedName(name = '') {
  return name.split('/').pop() || name
}

function deterministicTarball(name, version) {
  if (typeof name !== 'string' || typeof version !== 'string') return undefined
  return `https://registry.npmjs.org/${name}/-/${unscopedName(name)}-${version}.tgz`
}

function declaredJson(value) {
  return value == null ? undefined : JSON.stringify(value)
}

function npmOnlyJson(v) {
  // `NpmOnly::KEYS` in crates/aube-manifest/src/declared.rs; a resolver
  // test holds the two lists equal.
  const keys = ['acceptDependencies', 'workspaces']
  const declared = Object.fromEntries(keys.filter((key) => v[key] != null).map((key) => [key, v[key]]))
  return Object.keys(declared).length ? JSON.stringify(declared) : undefined
}

function hasTrustedPublisher(user) {
  return Boolean(
    user &&
      typeof user === 'object' &&
      user.trustedPublisher &&
      typeof user.trustedPublisher === 'object' &&
      typeof user.trustedPublisher.id === 'string' &&
      user.trustedPublisher.id,
  )
}

function hasProvenance(attestations) {
  const predicate = attestations?.provenance?.predicateType
  return typeof predicate === 'string' && /^https:\/\/slsa\.dev\/provenance\/v\d+$/.test(predicate)
}

async function fetchPopularNames(url) {
  const { res, body } = await fetchBodyWithRetry(url, undefined, (res) => res.text())
  if (!res.ok) throw new Error(`${url}: HTTP ${res.status}`)
  return parseNames(body, url)
}

// Wrap fetch and body reads to retry transient failures: socket resets /
// TLS hangups from npmjs.com can happen after headers arrive, while
// res.json() is still reading the body. Also retry 5xx and 429. 4xx
// other than 429 are permanent - propagate.
async function fetchBodyWithRetry(url, init, readBody, attempts = 5) {
  let delay = 1000
  for (let i = 1; i <= attempts; i++) {
    try {
      const res = await fetch(url, init)
      if (res.ok) return { res, body: await readBody(res) }
      if (res.status >= 400 && res.status < 500 && res.status !== 429) return { res }
      if (i === attempts) return { res }
      console.error(`  retry ${i}/${attempts - 1}: HTTP ${res.status}`)
    } catch (err) {
      if (i === attempts) throw err
      console.error(`  retry ${i}/${attempts - 1}: ${err.cause?.code ?? err.code ?? err.message}`)
    }
    await new Promise((r) => setTimeout(r, delay))
    delay *= 2
  }
  throw new Error('unreachable')
}

function validatePopularNames(names, source) {
  if (!Array.isArray(names)) throw new Error(`popular-name source ${source} must be a JSON array`)
  if (names.length !== 100000) {
    throw new Error(`popular-name source must contain exactly 100000 names, found ${names.length}`)
  }
  for (const [index, name] of names.entries()) {
    if (typeof name !== 'string' || !name || /[\u0009-\u000d\u0020]/.test(name)) {
      throw new Error(`popular-name source contains an invalid name at index ${index}`)
    }
  }
  if (new Set(names).size !== names.length) {
    throw new Error('popular-name source must contain exactly 100000 unique names')
  }
  return names
}

function parseNames(text, source) {
  const trimmed = text.trim()
  if (trimmed.startsWith('[')) return JSON.parse(trimmed)
  const lines = trimmed
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith('#'))
  if (lines.length && lines.every((line) => !/\s/.test(line))) return lines
  if (trimmed.includes('npmjs.com/package/')) return parseNpmRankHtml(trimmed)
  throw new Error(`could not parse package names from ${source}`)
}

function parseSelection(text, source) {
  const value = JSON.parse(text)
  if (value === null || typeof value !== 'object' || Array.isArray(value)) {
    throw new Error(`${source}: a selection is a JSON object of package name to versions`)
  }
  const selection = new Map()
  for (const [name, list] of Object.entries(value)) {
    if (!Array.isArray(list) || !list.length || !list.every((v) => typeof v === 'string')) {
      throw new Error(`${source}: ${name} must map to a non-empty array of version strings`)
    }
    selection.set(name, new Set(list))
  }
  if (!selection.size) throw new Error(`${source}: the selection is empty`)
  return selection
}

function parseNpmRankHtml(html) {
  const names = []
  const seen = new Set()
  for (const match of html.matchAll(/https:\/\/www\.npmjs\.com\/package\/([^"'<>?#\s]+)/g)) {
    const name = decodeURIComponent(match[1])
    if (!seen.has(name)) {
      seen.add(name)
      names.push(name)
    }
  }
  if (!names.length) throw new Error('could not parse package names from npm-rank HTML')
  return names
}

function encodePackageName(name) {
  return name.startsWith('@') ? name.replace('/', '%2F') : encodeURIComponent(name)
}
